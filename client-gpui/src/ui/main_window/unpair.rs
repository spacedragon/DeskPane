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
    unpair: fn(&mut V, String, &mut Context<V>),
) -> Div {
    let select_id = host_id.to_owned();
    let unpair_id = host_id.to_owned();
    let action = tr::unpair_device(&label, status.label());
    div()
        .flex_shrink_0()
        .h(px(36.))
        .pr(px(4.))
        .rounded(px(6.))
        .flex()
        .items_center()
        .when(selected, |row| row.bg(rgb(tokens::LIST_ACTIVE)))
        .hover(|row| row.bg(rgb(tokens::LIST_ACTIVE)))
        .child(
            div()
                .id(SharedString::from(format!("sidebar-host-{host_id}")))
                .role(Role::Button)
                .aria_label(label.clone())
                .aria_description(status.label())
                .tab_index(0)
                .focus_visible(|s| s.bg(rgb(tokens::CONTROL_TAG_BG)))
                .flex_1()
                .min_w_0()
                .h_full()
                .pl(px(10.))
                .pr(px(6.))
                .flex()
                .items_center()
                .gap(px(6.))
                .cursor_pointer()
                .text_color(rgb(if selected || status.reachable() {
                    tokens::FG
                } else {
                    tokens::SECONDARY_FG
                }))
                .when(selected, |el| el.font_weight(FontWeight::SEMIBOLD))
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
                .child(status_badge(status)),
        )
        .child(
            Button::new(SharedString::from(format!("sidebar-unpair-{host_id}")))
                .accessibility_label(action.clone())
                .tooltip(action)
                .icon(Icon::new(LucideIcon::Unlink).size(px(14.)))
                .ghost()
                .xsmall()
                .on_click(cx.listener(move |view, _, _, cx| unpair(view, unpair_id.clone(), cx))),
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

pub(super) struct UnpairDialog {
    host_id: String,
    label: String,
    failed: bool,
}

impl UnpairDialog {
    pub(super) fn new(host_id: String, hosts: &[PairedHostRecord]) -> Option<Self> {
        let host = hosts.iter().find(|h| h.host_id == host_id)?;
        Some(Self {
            host_id,
            label: device_label(host, hosts),
            failed: false,
        })
    }

    pub(super) fn finish(
        dialog: &mut Option<Self>,
        host_id: &str,
        remove: impl FnOnce() -> std::io::Result<()>,
    ) {
        if let Some(target) = dialog.as_mut().filter(|target| target.host_id == host_id) {
            if remove().is_ok() {
                *dialog = None;
            } else {
                target.failed = true;
            }
        }
    }

    pub(super) fn host_id(&self) -> &str {
        &self.host_id
    }

    pub(super) fn render<V: 'static>(
        &self,
        status: HostStatus,
        cx: &Context<V>,
        dismiss: fn(&mut V, &mut Context<V>),
        confirm: fn(&mut V, &str, &mut Context<V>),
    ) -> Div {
        let host_id = self.host_id.clone();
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
                    .when(self.failed, |modal| {
                        modal.child(
                            div()
                                .id("unpair-error")
                                .role(Role::Alert)
                                .aria_label(tr::unpair_failed())
                                .text_size(px(13.))
                                .text_color(rgb(tokens::DANGER_FG))
                                .child(tr::unpair_failed()),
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
                                    .small()
                                    .on_click(cx.listener(move |view, _, _, cx| {
                                        confirm(view, &host_id, cx)
                                    })),
                            ),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::{HostStatus, UnpairDialog, device_label, device_row};
    use crate::model::store::{ClientStoreData, PairedHostRecord, PairingStore};
    use deskpane_i18n as tr;
    use gpui_kit::{
        Context, IntoElement, Modifiers, ParentElement, Render, Styled, TestAppContext, Window,
        div, point, px, size,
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
        dialog: Option<UnpairDialog>,
        status: HostStatus,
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
                                |p, id, cx| {
                                    p.dialog = UnpairDialog::new(id, &p.data.hosts);
                                    cx.notify();
                                },
                            )
                        })),
                )
                .children(self.dialog.as_ref().map(|dialog| {
                    dialog.render(
                        self.status,
                        cx,
                        |p, cx| {
                            p.dialog = None;
                            cx.notify();
                        },
                        |p, id, cx| {
                            UnpairDialog::finish(&mut p.dialog, id, || {
                                p.data = p.store.remove_host(id, &p.data)?;
                                Ok(())
                            });
                            cx.notify();
                        },
                    )
                }))
        }
    }

    #[test]
    fn unpair_from_sidebar_is_local_and_bound_to_the_clicked_twin() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("client_hosts.json");
        let store = PairingStore::new(path.clone());
        store.save(&twins()).unwrap();
        let saved = fs::read(&path).unwrap();
        let mut app = TestAppContext::single();
        app.update(gpui_kit::init);
        let (view, cx) = app.add_window_view(|_, _| Probe {
            store,
            data: twins(),
            selected: "live".into(),
            dialog: None,
            status: HostStatus::Unknown,
        });
        cx.simulate_resize(size(px(900.), px(640.)));
        cx.simulate_accessibility_activation();
        cx.run_until_parked();
        let tree = cx.update(|window, _| window.debug_a11y_tree_json().unwrap());
        for (label, status) in [
            ("#1 · Twin", HostStatus::Unknown),
            ("#2 · Twin", HostStatus::Online),
        ] {
            assert!(tree.contains(&tr::unpair_device(label, status.label())));
        }
        let unlink = point(px(208.), px(18.));
        cx.simulate_click(unlink, Modifiers::none());
        cx.run_until_parked();
        let tree = cx.update(|window, _| window.debug_a11y_tree_json().unwrap());
        assert!(tree.contains(&tr::confirm_unpair("#1 · Twin")));
        // The modal must also intercept clicks over the row underneath it.
        cx.simulate_click(point(px(40.), px(18.)), Modifiers::none());
        view.read_with(cx, |p, _| {
            assert_eq!(p.selected, "live");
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

        view.update(cx, |p, cx| {
            p.status = HostStatus::NotFound;
            cx.notify();
        });
        cx.simulate_click(point(px(40.), px(18.)), Modifiers::none());
        view.read_with(cx, |p, _| assert_eq!(p.selected, "idle"));
        cx.simulate_click(unlink, Modifiers::none());
        view.update(cx, |p, cx| {
            p.selected = "live".into();
            UnpairDialog::finish(&mut p.dialog, "live", || panic!("wrong target"));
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
                    assert!(p.dialog.as_ref().unwrap().failed);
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
}
