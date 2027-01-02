use super::*;

// Number namesakes in saved order, before filtering. Only the ID drives actions.
pub(super) fn device_label(host: &PairedHostRecord, hosts: &[PairedHostRecord]) -> String {
    let mut namesakes = hosts.iter().filter(|h| h.host_name == host.host_name);
    if namesakes.clone().nth(1).is_some()
        && let Some(index) = namesakes.position(|h| h.host_id == host.host_id)
    {
        return format!("#{} · {}", index + 1, host.host_name);
    }
    host.host_name.clone()
}

pub(super) fn device_row<V: 'static>(
    host_id: &str,
    label: String,
    status: HostStatus,
    selected: bool,
    cx: &Context<V>,
    select: fn(&mut V, String, &mut Context<V>),
) -> Stateful<Div> {
    let select_id = host_id.to_owned();
    div()
        .id(SharedString::from(format!("sidebar-host-{host_id}")))
        .role(Role::Button)
        .aria_label(label.clone())
        .aria_description(status.label())
        .tab_index(0)
        .focus_visible(|s| s.bg(rgb(tokens::CONTROL_TAG_BG)))
        .flex_shrink_0()
        .h(px(36.))
        .px(px(10.))
        .rounded(px(6.))
        .flex()
        .items_center()
        .gap(px(10.))
        .cursor_pointer()
        .text_color(rgb(if selected || status.reachable() {
            tokens::FG
        } else {
            tokens::SECONDARY_FG
        }))
        .when(selected, |row| {
            row.bg(rgb(tokens::LIST_ACTIVE))
                .font_weight(FontWeight::SEMIBOLD)
        })
        .hover(|row| row.bg(rgb(tokens::LIST_ACTIVE)))
        .on_click(cx.listener(move |view, _, _, cx| select(view, select_id.clone(), cx)))
        .child(
            Icon::new(LucideIcon::Monitor)
                .size(px(16.))
                .text_color(rgb(if selected {
                    tokens::FG
                } else {
                    tokens::SECONDARY_FG
                })),
        )
        .child(div().flex_1().min_w_0().truncate().child(label))
        .child(status_badge(status))
}

pub(super) fn device_more<V: 'static>(
    host_id: &str,
    cx: &Context<V>,
    toggle: fn(&mut V, OpenPopover, &mut Context<V>),
) -> Button {
    let id = host_id.to_owned();
    Button::new("btn-device-more")
        .accessibility_label(tr::device_actions())
        .icon(Icon::new(LucideIcon::Ellipsis).size(px(16.)))
        .ghost()
        .with_size(px(28.))
        .tooltip(tr::device_actions())
        .on_click(
            cx.listener(move |view, _, _, cx| {
                toggle(view, OpenPopover::DeviceMore(id.clone()), cx)
            }),
        )
}

pub(super) fn device_menu<V: 'static>(
    host: &PairedHostRecord,
    cx: &Context<V>,
    copy: fn(&mut V, &str, &'static str, &mut Context<V>),
    unpair: fn(&mut V, String, &mut Context<V>),
) -> Div {
    let (address, label) = match host.address.strip_prefix(deskpane_iroh::PREFIX) {
        Some(ticket) => (ticket.to_owned(), tr::copy_ticket()),
        None => (host.route_label(), tr::copy_address()),
    };
    let id = host.host_id.clone();
    div()
        .absolute()
        .occlude()
        .left(px(412.))
        .top(px(52.))
        .w(px(190.))
        .p(px(6.))
        .rounded(px(8.))
        .bg(rgb(tokens::BG))
        .border_1()
        .border_color(rgb(tokens::BORDER))
        .shadow_lg()
        .flex()
        .flex_col()
        .gap(px(2.))
        .child(
            Button::new("pop-copy-addr")
                .label(label)
                .ghost()
                .small()
                .on_click(cx.listener(move |view, _, _, cx| copy(view, &address, label, cx))),
        )
        .child(
            Button::new("pop-unpair")
                .label(tr::unpair())
                .ghost()
                .small()
                .danger()
                .on_click(cx.listener(move |view, _, _, cx| unpair(view, id.clone(), cx))),
        )
}

fn status_badge(status: HostStatus) -> Div {
    div()
        .flex()
        .flex_shrink_0()
        .items_center()
        .gap(px(5.))
        .text_size(px(12.))
        .font_weight(FontWeight::NORMAL)
        .text_color(rgb(status.colors().1))
        .child(status_dot(status.colors().2, 7.))
        .child(status.label())
}

// A new grant can reuse the same Host ID. Keep only a comparison value
// for the lifetime of this dialog, never a token in view state or logs.
#[derive(Clone, PartialEq, Eq)]
pub(super) struct UnpairTarget {
    pub(super) host_id: String,
    fingerprint: String,
    grant: String,
}

impl UnpairTarget {
    fn new(host: &PairedHostRecord) -> Self {
        Self {
            host_id: host.host_id.clone(),
            fingerprint: host.cert_fingerprint.clone(),
            grant: crate::model::store::sha256_hex(host.auth_token.as_bytes()),
        }
    }

    pub(super) fn matches(&self, hosts: &[PairedHostRecord]) -> bool {
        hosts
            .iter()
            .find(|h| h.host_id == self.host_id)
            .is_some_and(|host| Self::new(host) == *self)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum UnpairError {
    Changed,
    Save,
}

pub(super) struct UnpairDialog {
    target: UnpairTarget,
    label: String,
    error: Option<UnpairError>,
    /// Confirmed, and not saved yet.
    removing: bool,
}

impl UnpairDialog {
    pub(super) fn new(host_id: String, hosts: &[PairedHostRecord]) -> Option<Self> {
        let host = hosts.iter().find(|h| h.host_id == host_id)?;
        Some(Self {
            target: UnpairTarget::new(host),
            label: device_label(host, hosts),
            error: None,
            removing: false,
        })
    }

    /// True if the device has to be removed now. `finish` has to follow.
    pub(super) fn confirm(dialog: &mut Option<Self>, target: &UnpairTarget, current: bool) -> bool {
        let open = dialog.as_mut().filter(|open| &open.target == target && !open.removing);
        let Some(open) = open else { return false };
        if open.error == Some(UnpairError::Changed) || !current {
            open.error = Some(UnpairError::Changed);
            return false;
        }
        open.error = None;
        open.removing = true;
        true
    }

    pub(super) fn finish(dialog: &mut Option<Self>, host_id: &str, saved: bool) {
        let open = dialog.as_mut().filter(|open| open.host_id() == host_id && open.removing);
        let Some(open) = open else { return };
        if saved {
            *dialog = None;
        } else {
            open.removing = false;
            open.error = Some(UnpairError::Save);
        }
    }

    /// A failure reads the list again. The numbers of namesakes may have
    /// moved, and a replaced pairing needs a new confirmation.
    pub(super) fn refresh(&mut self, hosts: &[PairedHostRecord]) {
        match hosts.iter().find(|h| h.host_id == self.target.host_id) {
            Some(host) if UnpairTarget::new(host) == self.target => self.label = device_label(host, hosts),
            _ => self.error = Some(UnpairError::Changed),
        }
    }

    pub(super) fn host_id(&self) -> &str {
        &self.target.host_id
    }

    pub(super) fn render<V: 'static>(
        &self,
        status: HostStatus,
        cx: &Context<V>,
        dismiss: fn(&mut V, &mut Context<V>),
        confirm: fn(&mut V, &UnpairTarget, &mut Context<V>),
    ) -> Div {
        let target = self.target.clone();
        let title = tr::confirm_unpair(&self.label);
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
                    .id("unpair-dialog")
                    .role(Role::AlertDialog)
                    .aria_label(title.clone())
                    .aria_description(format!("{} · {}", status.label(), tr::unpair_warning()))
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
                    .child(status_badge(status))
                    .child(
                        div()
                            .text_size(px(13.))
                            .text_color(rgb(tokens::MUTED_FG))
                            .child(tr::unpair_warning()),
                    )
                    .when_some(self.error, |modal, error| {
                        let message = match error {
                            UnpairError::Changed => tr::unpair_changed(),
                            UnpairError::Save => tr::unpair_failed(),
                        };
                        modal.child(
                            div()
                                .id("unpair-error")
                                .role(Role::Alert)
                                .aria_label(message)
                                .text_size(px(13.))
                                .text_color(rgb(tokens::DANGER_FG))
                                .child(message),
                        )
                    })
                    .child(
                        div()
                            .debug_selector(|| "unpair-actions".into())
                            .flex()
                            .justify_end()
                            .gap(px(8.))
                            .child(
                                Button::new("btn-cancel-unpair")
                                    .label(tr::cancel())
                                    .outline()
                                    .small()
                                    .on_click(cx.listener(move |view, _, _, cx| dismiss(view, cx))),
                            )
                            .child(
                                Button::new("btn-confirm-unpair")
                                    .label(tr::do_unpair())
                                    .danger()
                                    .disabled(self.removing || self.error == Some(UnpairError::Changed))
                                    .small()
                                    .on_click(cx.listener(move |view, _, _, cx| {
                                        confirm(view, &target, cx)
                                    })),
                            ),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::{HostStatus, OpenPopover, UnpairDialog, UnpairTarget, device_label, device_row};
    use crate::model::store::{ClientStoreData, PairedHostRecord, PairingStore};
    use deskpane_i18n as tr;
    use gpui_kit::{
        Context, IntoElement, KeyDownEvent, KeyUpEvent, Keystroke, Modifiers, ParentElement,
        Render, Styled, TestAppContext, Window, div, point, px, size,
    };
    use std::fs;

    fn twins() -> ClientStoreData {
        let host = |id: &str| PairedHostRecord {
            host_id: id.into(),
            host_name: "Twin".into(),
            address: "192.0.2.1".into(),
            port: 1,
            cert_fingerprint: String::new(),
            auth_token: "fixture".into(),
            clipboard_enabled: id == "live",
            selected_display_id: Some("screen".into()),
            client_id: None,
            wake_interfaces: Vec::new(),
            power_capable: None,
        };
        ClientStoreData {
            client_id: "test".into(),
            client_name: "Client".into(),
            hosts: vec![host("idle"), host("live")],
        }
    }

    // Drive the real sidebar and dialog against a temporary profile, without
    // constructing the native bridge or starting discovery.
    struct Probe {
        store: PairingStore,
        data: ClientStoreData,
        selected: String,
        menu: OpenPopover,
        dialog: Option<UnpairDialog>,
        status: HostStatus,
    }

    impl Probe {
        fn request(&mut self, id: String, cx: &mut Context<Self>) {
            self.menu = OpenPopover::None;
            self.dialog = UnpairDialog::new(id, &self.data.hosts);
            cx.notify();
        }
    }

    impl Render for Probe {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let hosts = &self.data.hosts;
            div()
                .relative()
                .size_full()
                .child(
                    div()
                        .w(px(224.))
                        .flex()
                        .flex_col()
                        .children(hosts.iter().map(|h| {
                            device_row(
                                &h.host_id,
                                device_label(h, hosts),
                                if h.host_id == "live" {
                                    HostStatus::Online
                                } else {
                                    self.status
                                },
                                h.host_id == self.selected,
                                cx,
                                |p, id, cx| {
                                    p.selected = id;
                                    cx.notify();
                                },
                            )
                        })),
                )
                .child(
                    div()
                        .absolute()
                        .left(px(412.))
                        .top(px(12.))
                        .child(super::device_more(&self.selected, cx, |p, menu, cx| {
                            p.menu = menu;
                            cx.notify();
                        })),
                )
                .children(match &self.menu {
                    OpenPopover::DeviceMore(id) => {
                        hosts.iter().find(|h| &h.host_id == id).map(|host| {
                            super::device_menu(
                                host,
                                cx,
                                |_, _, _, _| panic!("unexpected copy"),
                                Self::request,
                            )
                        })
                    }
                    _ => None,
                })
                .children(self.dialog.as_ref().map(|dialog| {
                    dialog.render(
                        self.status,
                        cx,
                        |p, cx| {
                            p.dialog = None;
                            cx.notify();
                        },
                        |p, target, cx| {
                            let current = target.matches(&p.data.hosts);
                            if UnpairDialog::confirm(&mut p.dialog, target, current) {
                                let removed = p.store.remove_host(&target.host_id, &p.data).ok();
                                let saved = removed.is_some();
                                if let Some(data) = removed.or_else(|| p.store.reload().ok()) {
                                    p.data = data;
                                }
                                UnpairDialog::finish(&mut p.dialog, &target.host_id, saved);
                            }
                            if let Some(dialog) = &mut p.dialog {
                                dialog.refresh(&p.data.hosts);
                            }
                            cx.notify();
                        },
                    )
                }))
        }
    }

    #[test]
    fn sidebar_row_has_no_unpair_button_and_supports_full_width_and_keyboard() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("client_hosts.json");
        let mut data = twins();
        data.hosts.push(PairedHostRecord {
            host_id: "long".into(),
            host_name: "Very Long Engineering Workstation Name 2026".into(),
            address: "192.0.2.2".into(),
            port: 1,
            cert_fingerprint: String::new(),
            auth_token: "fixture".into(),
            clipboard_enabled: false,
            selected_display_id: None,
            client_id: None,
            wake_interfaces: Vec::new(),
            power_capable: None,
        });
        fs::write(&path, serde_json::to_vec(&data).unwrap()).unwrap();
        let mut app = TestAppContext::single();
        app.update(gpui_kit::init);
        let (view, cx) = app.add_window_view(|_, _| Probe {
            store: PairingStore::new(path),
            data,
            selected: "live".into(),
            menu: OpenPopover::None,
            dialog: None,
            status: HostStatus::NotFound,
        });
        cx.simulate_resize(size(px(900.), px(640.)));
        cx.simulate_accessibility_activation();
        cx.run_until_parked();
        let tree_json = cx.update(|window, _| window.debug_a11y_tree_json().unwrap());
        let tree: serde_json::Value = serde_json::from_str(&tree_json).unwrap();
        let buttons: Vec<_> = tree["nodes"]
            .as_object()
            .unwrap()
            .values()
            .filter(|node| node["aria"]["role"] == "Button")
            .collect();
        // Only the 3 sidebar rows and the header "…" button exist; no per-row unpair button.
        assert_eq!(buttons.len(), 4, "{tree_json}");
        assert!(buttons.iter().any(|n| n["aria"]["label"] == "#1 · Twin"));
        assert!(buttons.iter().any(|n| n["aria"]["label"] == "#2 · Twin"));
        assert!(
            buttons
                .iter()
                .any(|n| n["aria"]["label"] == "Very Long Engineering Workstation Name 2026")
        );
        assert!(buttons.iter().any(|n| n["aria"]["label"] == tr::device_actions()));

        // Clicking near the right edge of a row selects it instead of opening an unpair dialog.
        cx.simulate_click(point(px(214.), px(18.)), Modifiers::none());
        cx.run_until_parked();
        view.read_with(cx, |p, _| {
            assert_eq!(p.selected, "idle");
            assert!(p.dialog.is_none());
        });

        // Keyboard focus + Enter/Space activates sidebar rows (click above focused row 0).
        for (key, expected) in [("space", "live"), ("enter", "long")] {
            cx.update(|window, cx| window.focus_next(cx));
            cx.run_until_parked();
            let keystroke =
                cx.update(|_, cx| Keystroke::parse_with_os(key, cx.platform_info().os).unwrap());
            cx.simulate_event(KeyDownEvent {
                keystroke: keystroke.clone(),
                is_held: false,
                prefer_character_input: false,
            });
            cx.simulate_event(KeyUpEvent { keystroke });
            cx.run_until_parked();
            view.read_with(cx, |p, _| {
                assert_eq!(p.selected, expected);
                assert!(p.dialog.is_none());
            });
        }
        // Next tab stop is the header "…" menu button for the newly selected long-named device.
        cx.update(|window, cx| window.focus_next(cx));
        cx.run_until_parked();
        let enter =
            cx.update(|_, cx| Keystroke::parse_with_os("enter", cx.platform_info().os).unwrap());
        cx.simulate_event(KeyDownEvent {
            keystroke: enter.clone(),
            is_held: false,
            prefer_character_input: false,
        });
        cx.simulate_event(KeyUpEvent { keystroke: enter });
        cx.run_until_parked();
        view.read_with(cx, |p, _| {
            assert_eq!(p.menu, OpenPopover::DeviceMore("long".into()));
        });
    }

    #[test]
    fn unpair_from_device_menu_works_for_not_found_and_failed_devices() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("client_hosts.json");
        let store = PairingStore::new(path.clone());
        fs::write(&path, serde_json::to_vec(&twins()).unwrap()).unwrap();
        let saved = fs::read(&path).unwrap();
        let mut app = TestAppContext::single();
        app.update(gpui_kit::init);
        let (view, cx) = app.add_window_view(|_, _| Probe {
            store,
            data: twins(),
            selected: "live".into(),
            menu: OpenPopover::None,
            dialog: None,
            status: HostStatus::NotFound,
        });
        cx.simulate_resize(size(px(900.), px(640.)));
        cx.simulate_accessibility_activation();
        cx.run_until_parked();

        // Select the offline (NotFound) twin and open the "…" menu to unpair.
        cx.simulate_click(point(px(40.), px(18.)), Modifiers::none());
        cx.run_until_parked();
        view.read_with(cx, |p, _| assert_eq!(p.selected, "idle"));
        cx.simulate_click(point(px(425.), px(25.)), Modifiers::none());
        cx.run_until_parked();
        cx.simulate_click(point(px(480.), px(96.)), Modifiers::none());
        cx.run_until_parked();
        let tree = cx.update(|window, _| window.debug_a11y_tree_json().unwrap());
        assert!(tree.contains(&tr::confirm_unpair("#1 · Twin")));
        // The modal must also intercept clicks over the row underneath it.
        cx.simulate_click(point(px(40.), px(54.)), Modifiers::none());
        view.read_with(cx, |p, _| {
            assert_eq!(p.selected, "idle");
            let dialog = p.dialog.as_ref().unwrap();
            assert_eq!(dialog.host_id(), "idle");
            assert_eq!(dialog.label, "#1 · Twin");
        });
        let actions = cx.debug_bounds("unpair-actions").unwrap();
        cx.simulate_click(
            point(actions.right() - px(90.), actions.center().y),
            Modifiers::none(),
        );
        cx.run_until_parked();
        view.read_with(cx, |p, _| assert!(p.dialog.is_none()));
        assert_eq!(fs::read(&path).unwrap(), saved);

        // Repeat when the device is in Failed state, covering wrong-target guard and save failure.
        view.update(cx, |p, cx| {
            p.status = HostStatus::Failed;
            cx.notify();
        });
        cx.run_until_parked();
        cx.simulate_click(point(px(425.), px(25.)), Modifiers::none());
        cx.run_until_parked();
        cx.simulate_click(point(px(480.), px(96.)), Modifiers::none());
        view.update(cx, |p, cx| {
            p.selected = "live".into();
            let other = UnpairTarget::new(&p.data.hosts[1]);
            assert!(!UnpairDialog::confirm(&mut p.dialog, &other, true), "wrong target");
            for id in ["live", "idle"] {
                UnpairDialog::finish(&mut p.dialog, id, true);
                assert!(p.dialog.is_some(), "not confirmed");
            }
            cx.notify();
        });
        fs::write(&path, b"{").unwrap();
        for failed in [true, false] {
            cx.run_until_parked();
            let actions = cx.debug_bounds("unpair-actions").unwrap();
            cx.simulate_click(
                point(actions.right() - px(20.), actions.center().y),
                Modifiers::none(),
            );
            cx.run_until_parked();
            view.read_with(cx, |p, _| {
                assert_eq!(p.selected, "live");
                if failed {
                    assert!(p.dialog.as_ref().unwrap().error.is_some());
                    assert_eq!(p.data, twins());
                } else {
                    assert!(p.dialog.is_none());
                    assert_eq!(p.data.hosts, twins().hosts[1..]);
                }
            });
            if failed {
                let tree = cx.update(|window, _| window.debug_a11y_tree_json().unwrap());
                assert!(tree.contains(tr::unpair_failed()));
                assert_eq!(fs::read(&path).unwrap(), b"{");
                fs::write(&path, &saved).unwrap();
            }
        }
        assert_eq!(PairingStore::new(path).load().hosts, twins().hosts[1..]);
    }

    #[test]
    fn unpair_from_device_menu_requires_new_confirmation_after_repairing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("client_hosts.json");
        fs::write(&path, serde_json::to_vec(&twins()).unwrap()).unwrap();
        let mut app = TestAppContext::single();
        app.update(gpui_kit::init);
        let (view, cx) = app.add_window_view(|_, _| Probe {
            store: PairingStore::new(path.clone()),
            data: twins(),
            selected: "idle".into(),
            menu: OpenPopover::None,
            dialog: None,
            status: HostStatus::Unknown,
        });
        cx.simulate_resize(size(px(900.), px(640.)));
        for replace in [true, false] {
            cx.run_until_parked();
            cx.simulate_click(point(px(425.), px(25.)), Modifiers::none());
            cx.run_until_parked();
            cx.simulate_click(point(px(480.), px(96.)), Modifiers::none());
            view.update(cx, |p, cx| {
                assert_eq!(p.dialog.as_ref().unwrap().host_id(), "idle");
                if replace {
                    let mut next = p.data.hosts[0].clone();
                    next.auth_token = "new".into();
                    p.data = p.store.upsert_host(next, &p.data).unwrap();
                    cx.notify();
                }
            });
            cx.run_until_parked();
            let actions = cx.debug_bounds("unpair-actions").unwrap();
            cx.simulate_click(
                point(actions.right() - px(20.), actions.center().y),
                Modifiers::none(),
            );
            cx.run_until_parked();
            if replace {
                view.read_with(cx, |p, _| {
                    assert!(p.dialog.as_ref().unwrap().error == Some(super::UnpairError::Changed));
                    assert!(p.store.load().hosts[0].auth_token == "new");
                });
                let actions = cx.debug_bounds("unpair-actions").unwrap();
                cx.simulate_click(
                    point(actions.right() - px(90.), actions.center().y),
                    Modifiers::none(),
                );
                view.read_with(cx, |p, _| assert!(p.dialog.is_none()));
            }
        }
        assert!(PairingStore::new(path).load().hosts == twins().hosts[1..]);
    }

    #[test]
    fn unpair_after_another_client_saved_retries_or_asks_again() {
        for replace in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("client_hosts.json");
            fs::write(&path, serde_json::to_vec(&twins()).unwrap()).unwrap();
            let mut app = TestAppContext::single();
            app.update(gpui_kit::init);
            let (view, cx) = app.add_window_view(|_, _| Probe {
                store: PairingStore::new(path.clone()),
                data: twins(),
                selected: "idle".into(),
                menu: OpenPopover::None,
                dialog: UnpairDialog::new("live".into(), &twins().hosts),
                status: HostStatus::Unknown,
            });
            cx.simulate_resize(size(px(900.), px(640.)));
            let confirm = |cx: &mut gpui_kit::VisualTestContext| {
                cx.run_until_parked();
                let actions = cx.debug_bounds("unpair-actions").unwrap();
                cx.simulate_click(point(actions.right() - px(20.), actions.center().y), Modifiers::none());
                cx.run_until_parked();
            };
            let other = PairingStore::new(path.clone());
            let saved = if replace {
                let mut next = twins().hosts[1].clone();
                next.auth_token = "new".into();
                other.upsert_host(next, &twins()).unwrap()
            } else {
                other.remove_host("idle", &twins()).unwrap()
            };
            confirm(cx);
            view.read_with(cx, |p, _| {
                let dialog = p.dialog.as_ref().unwrap();
                assert!(p.data == saved && p.store.load() == saved);
                assert!(dialog.error == Some(if replace { super::UnpairError::Changed } else { super::UnpairError::Save }));
                // Without its namesake it no longer needs a number.
                assert_eq!(dialog.label, if replace { "#2 · Twin" } else { "Twin" });
            });
            confirm(cx);
            view.read_with(cx, |p, _| {
                assert_eq!(p.dialog.is_some(), replace);
                assert!(p.store.load().hosts == if replace { saved.hosts } else { Vec::new() });
            });
        }
    }
}
