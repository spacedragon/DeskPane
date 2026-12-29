//! Render only the Host's current offer. Purpose selects the next one.
use super::*;
use deskpane_host::local::{AccessPanel, Block, OfferStatus, Reach, Visitor};

#[cfg(any(windows, target_os = "linux"))]
fn tray_seconds(seconds: u64, elapsed: bool) -> u64 {
    if cfg!(target_os = "linux") && seconds > 60 {
        if elapsed { seconds / 60 * 60 } else { seconds.div_ceil(60) * 60 }
    } else {
        seconds
    }
}

#[derive(Clone, Copy)]
enum CopyItem { Number, Invitation, Link }

fn actions() -> Div {
    div().flex().items_center().flex_wrap().gap(px(8.0))
}

impl LocalHostPanel {
    #[cfg(any(windows, target_os = "linux"))]
    pub(super) fn tray_access(&self) -> String {
        let mut parts = vec![tr::remote_access().to_owned()];
        if let Some(s) = &self.status.snapshot
            && let Some(a) = &s.access
        {
            if matches!(a.status, OfferStatus::Withdrawing | OfferStatus::RemovalFailed) {
                parts.extend(a.tray_notice());
                return parts.join(" · ");
            }
            parts.extend(a.number.clone());
            if !s.enabled { parts.push(tr::control_paused().into()); }
            if let Some(wait) = s.retry_seconds { parts.push(tr::code_retry(tray_seconds(wait, false))); }
            for visitor in &a.visitors {
                let seconds = tray_seconds(visitor.seconds, visitor.connected);
                let state = if visitor.connected {
                    tr::guest_in_use(format_duration_hms(seconds))
                } else if seconds > 0 {
                    tr::guest_gap(format!("{}:{:02}", seconds / 60, seconds % 60))
                } else {
                    tr::guest_idle().to_owned()
                };
                parts.push(format!("{} · {state}", visitor.name));
            }
            if s.seconds > 0 {
                parts.push(a.purpose.title().into());
                let seconds = tray_seconds(s.seconds, false);
                parts.push(tr::expires_in(seconds / 60, seconds % 60));
            }
            parts.extend(a.tray_notice());
        }
        parts.join(" · ")
    }

    fn copy_access(&mut self, shown: Snapshot, item: CopyItem, cx: &mut Context<Self>) {
        let control = self.control.clone();
        let revision = self.offer.revision();
        cx.spawn(async move |this, cx| {
            let status = cx.background_spawn(async move { control.status() }).await;
            let _ = this.update(cx, |this, cx| {
                let latest = status.snapshot.as_ref();
                if !this.offer.observe(revision, latest) { return; }
                this.error = match latest.and_then(|s| match item {
                    CopyItem::Number => shown.selected_number(s),
                    CopyItem::Invitation => shown.selected_copy(s, false, false),
                    CopyItem::Link => shown.selected_copy(s, true, false),
                }) {
                    Some(text) if matches!(item, CopyItem::Number) =>
                        (!NativeBridge::local_clipboard_write_string(&text)).then(|| tr::copy_failed().into()),
                    Some(text) => Self::copy_private(&text).err().map(|_| tr::copy_failed().to_owned()),
                    None => Some(tr::menu_changed().to_owned()),
                };
                this.apply(status, cx);
            });
        }).detach();
    }

    fn copy_value(&self, id: &'static str, value: &str, cx: &mut Context<Self>) -> Button {
        let value = value.to_owned();
        self.button(id, tr::copy(), cx, move |this, cx| {
            this.error = (!NativeBridge::local_clipboard_write_string(&value))
                .then(|| tr::copy_failed().into());
            cx.notify();
        })
    }

    fn end_button(&self, id: &str, guest: &Visitor, cx: &mut Context<Self>) -> Button {
        let visitor = guest.id.clone();
        // Keep a pending pointer press attached to this visitor even when
        // the list changes between pointer down and pointer up.
        let id = SharedString::from(format!("{id}:{visitor}"));
        self.button(id, tr::end_guest(), cx, move |this, cx| {
            this.run(
                Action::Request(|id| Request::EndVisit { id }, visitor.clone()),
                cx,
            );
        })
    }

    pub(super) fn render_visitors(
        &self,
        panel: &AccessPanel,
        cx: &mut Context<Self>,
    ) -> Option<Div> {
        if panel.visitors.is_empty() {
            return None;
        }
        Some(
            card(tr::host_visits()).children(panel.visitors.iter().map(|v| {
                let state = if v.connected {
                    tr::guest_in_use(format_duration_hms(v.seconds))
                } else if v.seconds > 0 {
                    tr::guest_gap(format!("{}:{:02}", v.seconds / 60, v.seconds % 60))
                } else {
                    tr::guest_idle().to_owned()
                };
                actions()
                    .child(div().flex_1().min_w_0().truncate().child(v.name.clone()))
                    .child(muted(state))
                    .child(self.end_button("end-visit", v, cx))
            })),
        )
    }

    pub(super) fn render_access(
        &self,
        s: &Snapshot,
        panel: &AccessPanel,
        cx: &mut Context<Self>,
    ) -> Div {
        let waiting = panel.change.blocked();
        let blocked = panel.blocked.is_some();
        let active = s.seconds > 0;
        let expected = panel.offer_id();
        let generation = panel.generation;
        // A press cannot carry over to a refreshed invitation.
        let copy_id = |item: &str| SharedString::from(format!(
            "copy-{item}-{generation}-{:?}-{:?}-{}", panel.number, panel.reach, panel.link_available()
        ));
        let choice = self.offer.purpose;
        let mut view = card(tr::host_code());
        if let Some(number) = &panel.number {
            let shown = s.clone();
            view = view.child(
                actions()
                    .child(muted(tr::short_number()))
                    .child(
                        div()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_size(px(20.0))
                            .child(number.clone()),
                    )
                    .child(self.button(copy_id("number"), tr::copy(), cx, move |this, cx| {
                        this.copy_access(shown.clone(), CopyItem::Number, cx)
                    }))
                    .child(
                        self.button("number-change", tr::number_change(), cx, |this, cx| {
                            #[cfg(windows)]
                            if matches!(this.status.owner, HostOwner::Service(_))
                                && matches!(deskpane_host::local::windows::panel_request(), Request::AccessStatus {}) {
                                // The elevated helper confirms the change.
                                this.run(Action::plain(|_| Request::ChangeNumber {}), cx);
                                return;
                            }
                            this.ask(
                                Confirm {
                                    title: tr::number_confirm().into(),
                                    detail: tr::number_effect().into(),
                                    button: tr::number_change(),
                                    danger: true,
                                    action: Action::plain(|_| Request::ChangeNumber {}),
                                },
                                cx,
                            )
                        })
                        .disabled(
                            !s.enabled
                                || self.busy
                                || waiting
                                || !matches!(panel.reach, Reach::Ready | Reach::Stale),
                        ),
                    ),
            );
        }
        view = view
            .children(panel.availability().map(muted))
            .children(panel.result().map(muted));
        if let Some(lan) = &s.addresses.lan {
            view = view.child(
                actions()
                    .child(muted(tr::lan_address()))
                    .child(lan.clone())
                    .child(self.copy_value("copy-lan", lan, cx)),
            );
        }
        if active {
            view = view
                .child(
                    actions()
                        .px(px(14.))
                        .py(px(10.))
                        .rounded(px(8.))
                        .bg(rgb(tokens::BORDER_SUBTLE))
                        .child(panel.purpose.title())
                        .when(panel.purpose == Use::Temporary && s.system_sharing.is_some(), |row| {
                            row.child(muted(if panel.audio { tr::offer_sound() } else { tr::offer_silent() }))
                        })
                        .children(s.display_code().map(|code| {
                            div()
                                .text_size(px(28.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .child(code)
                        }))
                        .child(muted(tr::expires_in(s.seconds / 60, s.seconds % 60))),
                )
                .child(
                    actions()
                        .when(s.code.is_some(), |row| {
                            let label = if panel.purpose == Use::Legacy {
                                tr::copy_pairing_info()
                            } else if panel.number.is_some()
                                && matches!(panel.reach, Reach::Ready | Reach::Stale)
                                && panel.status == OfferStatus::Open
                            {
                                tr::copy_invite()
                            } else {
                                tr::copy_code()
                            };
                            let shown = s.clone();
                            row.child(self.button(copy_id("invitation"), label, cx, move |this, cx| {
                                this.copy_access(shown.clone(), CopyItem::Invitation, cx)
                            }))
                            .when(panel.link_available(), |row| {
                                let shown = s.clone();
                                row.child(self.button(
                                    copy_id("link"),
                                    tr::copy_link(),
                                    cx,
                                    move |this, cx| this.copy_access(shown.clone(), CopyItem::Link, cx),
                                ))
                            })
                        })
                        .child(self.button(SharedString::from(format!("void-{generation}")), tr::void_offer(), cx, move |this, cx| {
                            this.run(Action::Void(expected), cx)
                        })),
                );
        }
        if let Some(message) = panel.receipt() {
            view = view.child(muted(format!("{} · {message}", panel.purpose.title())));
        }
        if panel.status == OfferStatus::RemovalFailed {
            view = view.child(self.button(SharedString::from(format!("retry-{generation}")), tr::retry_offer(), cx, move |this, cx| {
                this.run(Action::Void(expected), cx)
            }));
        }
        if let Some(reason) = panel.blocker() {
            view = view.child(
                actions()
                    .child(
                        div()
                            .flex_1()
                            .text_size(px(13.))
                            .text_color(rgb(tokens::WARNING_FG))
                            .child(reason),
                    )
                    .children(
                        panel
                            .visitors
                            .iter()
                            .find(|g| g.connected && panel.blocked == Some(Block::Guest))
                            .map(|v| self.end_button("release-guest", v, cx)),
                    ),
            );
        }
        if !s.enabled { view = view.child(muted(tr::control_paused())); }
        if active { view = view.child(muted(tr::next_offer())); }
        if panel.reach != Reach::LocalOnly {
            view = view.child(
                actions().children([Use::Temporary, Use::Pair].into_iter().enumerate().map(
                    |(i, purpose)| {
                        self.button(("purpose", i), purpose.title(), cx, move |this, cx| {
                            this.offer.purpose = purpose;
                            this.offer.audio = false;
                            cx.notify();
                        })
                        .when(choice == purpose, |b| b.primary())
                        .disabled(!s.enabled || (blocked && purpose == Use::Pair))
                    },
                )),
            );
        }
        if panel.reach == Reach::LocalOnly && choice != Use::Legacy {
            return view.child(
                self.button("legacy-offer", tr::use_legacy(), cx, |this, cx| {
                    this.offer.purpose = Use::Legacy;
                    this.offer.audio = false;
                    cx.notify();
                })
                .ghost()
                .disabled(!s.enabled || blocked),
            );
        }
        view = view.child(muted(choice.hint()));
        #[cfg(target_os = "linux")]
        if choice == Use::Temporary && s.system_sharing.is_some() {
            if active { view = view.child(muted(tr::next_audio())); }
            view = view.child(
                actions().child(
                    gpui_kit::component::checkbox::Checkbox::new("guest-audio")
                        .label(tr::visit_audio())
                        .checked(self.offer.audio)
                        .on_change(cx.listener(|this, enabled: &bool, _, cx| {
                            this.offer.audio = *enabled;
                            cx.notify();
                        })),
                ),
            );
        }
        if choice != Use::Temporary && matches!(self.status.owner, HostOwner::Service(_)) {
            view = view.child(muted(tr::service_code_warning()));
        }
        if choice == Use::Legacy {
            view = view.children(s.retry_seconds.map(|n| muted(tr::code_retry(n))));
        }
        let generate = match choice {
            Use::Legacy => tr::make_digits(),
            _ if active => tr::generate_again(),
            _ => tr::make_code(),
        };
        view.child(
            actions()
                .child(
                    self.button(SharedString::from(format!("create-offer-{choice:?}-{generation}")), generate, cx, move |this, cx| {
                        let audio = std::mem::take(&mut this.offer.audio);
                        this.run(Action::Create(choice, audio, expected), cx);
                    })
                    .primary()
                    .disabled(
                        self.busy || !s.allows_code(choice),
                    ),
                )
                .when(active, |row| row.child(muted(tr::replace_offer())))
                .when(choice != Use::Legacy, |row| {
                    row.child(
                        self.button("legacy-offer", tr::use_legacy(), cx, |this, cx| {
                            this.offer.purpose = Use::Legacy;
                            this.offer.audio = false;
                            cx.notify();
                        })
                        .ghost()
                        .disabled(!s.enabled || blocked),
                    )
                }),
        )
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::tray_seconds;

    #[test]
    fn tray_time_changes_only_at_minute_boundaries_until_the_last_minute() {
        assert_eq!(tray_seconds(119, false), tray_seconds(61, false));
        assert_eq!(tray_seconds(61, false), 120);
        assert_eq!(tray_seconds(119, true), 60);
        assert_eq!(tray_seconds(59, false), 59);
        assert_eq!(tray_seconds(58, false), 58);
    }
}
