use super::*;
use crate::mcp::policy::{GrantScope, McpAction};
use crate::ui::updates::{Phase, explain};
use crate::ui::theme::{build_details, format_date_time};
use crate::update::{self, Release};

pub(super) fn sidebar_entry<V: 'static>(
    selected: bool,
    update: bool,
    cx: &Context<V>,
    activate: fn(&mut V, &mut Context<V>),
) -> Stateful<Div> {
    div()
        .id("app-settings")
        .role(Role::Button)
        .aria_label(tr::app_settings())
        .when(update, |row| row.aria_description(tr::update_badge()))
        .aria_toggled(if selected {
            Toggled::True
        } else {
            Toggled::False
        })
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
        .when(selected, |row| {
            row.bg(rgb(tokens::LIST_ACTIVE))
                .font_weight(FontWeight::SEMIBOLD)
        })
        .hover(|s| s.bg(rgb(tokens::LIST_ACTIVE)))
        .on_click(cx.listener(move |view, _, _, cx| activate(view, cx)))
        .child(
            Icon::new(LucideIcon::Settings)
                .size(px(16.))
                .text_color(rgb(if selected {
                    tokens::FG
                } else {
                    tokens::SECONDARY_FG
                })),
        )
        .child(div().flex_1().child(tr::app_settings()))
        .when(update, |row| {
            row.child(
                div()
                    .px(px(7.))
                    .py(px(1.))
                    .rounded(px(8.))
                    .bg(rgb(tokens::CONTROL_TAG_BG))
                    .text_color(rgb(tokens::CONTROL_TAG_FG))
                    .text_size(px(11.))
                    .child(tr::update_badge()),
            )
        })
}

pub(super) enum LanguageSave {
    Idle,
    Saved,
    Failed,
}

fn setting_switch(
    id: &'static str,
    label: &'static str,
    hint: &'static str,
    on: bool,
    change: impl Fn(&bool, &mut Window, &mut App) + 'static,
) -> Div {
    setting_switch_with_disabled(id, label, hint, on, false, change)
}

fn setting_switch_with_disabled(
    id: &'static str,
    label: &'static str,
    hint: &'static str,
    on: bool,
    disabled: bool,
    change: impl Fn(&bool, &mut Window, &mut App) + 'static,
) -> Div {
    div()
        .flex()
        .items_center()
        .justify_between()
        .gap(px(16.))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .gap(px(4.))
                .text_size(px(13.))
                .child(label)
                .child(setting_hint(hint)),
        )
        .child(
            Switch::new(id)
                .accessibility_label(label)
                .checked(on)
                .disabled(disabled)
                .color(rgb(0x3B82F6))
                .on_change(change),
        )
}

impl MainWindowView {
    fn choose_language(&mut self, tag: &str, window: &mut Window, cx: &mut Context<Self>) {
        if let Err(err) = self
            .controller
            .update(cx, |ctrl, cx| ctrl.set_language(tag, cx))
        {
            tracing::warn!(?err, "failed to persist language setting");
            self.language_save = LanguageSave::Failed;
        } else {
            self.language_save = LanguageSave::Saved;
            // Keep input values, selection and focus intact across a locale change.
            for (input, hint) in [
                (&self.search_input, tr::search_devices()),
                (&self.app_launcher_search, tr::remote_apps_launcher_search_placeholder()),
                (&self.mcp_agent_input, tr::mcp_agent_placeholder()),
            ]
            .into_iter()
            .chain(self.pairing.hints())
            {
                input.update(cx, |state, cx| state.set_placeholder(hint, window, cx));
            }
        }
        cx.notify();
    }

    fn language_card(&self, cx: &Context<Self>) -> Div {
        let ctrl = self.controller.read(cx);
        let title = section_title(LucideIcon::Languages, tr::language());
        let choices = [
            ("", tr::system_language()),
            ("zh-Hans", tr::simplified()),
            ("zh-Hant", tr::traditional()),
            ("en", "English"),
        ];
        settings_card()
            .child(match self.language_save {
                LanguageSave::Idle => title,
                LanguageSave::Saved => title.child(setting_hint(tr::language_applied())),
                LanguageSave::Failed => title.child(
                    setting_hint(tr::language_save_failed()).text_color(rgb(tokens::DANGER_FG)),
                ),
            })
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap_2()
                    .children(
                        choices
                            .into_iter()
                            .enumerate()
                            .map(|(index, (tag, label))| {
                                Button::new(("language", index))
                                    .label(label)
                                    .small()
                                    .when(tag != ctrl.language(), |b| b.outline())
                                    .when(tag == ctrl.language(), |b| b.primary())
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.choose_language(tag, window, cx)
                                    }))
                            }),
                    ),
            )
    }

    fn privacy_card(&self, cx: &Context<Self>) -> Div {
        let ctrl = self.controller.read(cx);
        let on = ctrl.keeps_last_picture();
        settings_card()
            .child(section_title(LucideIcon::Image, tr::privacy()))
            .child(setting_switch(
                "keep-last-picture",
                tr::keep_last_picture(),
                if ctrl.prefs_store.preview_save_pending() {
                    tr::preview_opt_out_pending()
                } else {
                    tr::keep_last_picture_hint()
                },
                on,
                cx.listener(|this, keep: &bool, _, cx| {
                    let saved = this.controller.update(cx, |ctrl, _| ctrl.set_keeps_last_picture(*keep));
                    this.report_saved(saved, cx);
                }),
            ))
    }

    fn report_saved(&mut self, saved: std::io::Result<()>, cx: &mut Context<Self>) {
        if let Err(error) = saved {
            tracing::warn!(%error, "failed to save a setting");
            self.controller.update(cx, |ctrl, _| {
                ctrl.push_notice(NoticeLevel::Error, tr::preferences_save_failed().into())
            });
        }
        cx.notify();
    }

    fn about_card(&self, cx: &Context<Self>) -> Div {
        let updates = self.controller.read(cx).updates.read(cx);
        settings_card()
            .child(
                section_title(LucideIcon::Info, tr::about_deskpane())
                    .child(setting_hint(tr::app_version(deskpane_host::FULL_VERSION)))
                    .child(
                        Button::new("copy-version")
                            .icon(Icon::new(LucideIcon::Copy).size(px(13.)))
                            .ghost()
                            .xsmall()
                            .accessibility_label(tr::copy_version())
                            .tooltip(tr::copy_version())
                            .on_click(|_, _, cx| {
                                let text = format!("DeskPane {}", deskpane_host::FULL_VERSION);
                                cx.write_to_clipboard(ClipboardItem::new_string(text));
                            }),
                    ),
            )
            .child(setting_hint(build_details(
                deskpane_host::released(),
                deskpane_host::committed(),
                deskpane_host::MODIFIED,
            )))
            .child(self.update_status(cx))
            .child(setting_switch(
                "automatic-updates",
                tr::automatic_update_check(),
                tr::automatic_update_check_hint(),
                updates.automatic(),
                cx.listener(|this, on: &bool, _, cx| {
                    let saved = this
                        .controller
                        .update(cx, |ctrl, cx| ctrl.set_automatic_updates(*on, cx));
                    this.report_saved(saved, cx);
                }),
            ))
    }

    fn update_status(&self, cx: &Context<Self>) -> Div {
        let entity = self.controller.read(cx).updates.clone();
        let updates = entity.read(cx);
        let button = |id: &'static str,
                      label: &'static str,
                      click: fn(&mut crate::ui::updates::Updater, &mut Context<crate::ui::updates::Updater>)| {
            let entity = entity.clone();
            Button::new(id)
                .label(label)
                .small()
                .on_click(move |_, _, cx| entity.update(cx, click))
        };
        let check = |label| button("check-updates", label, |u, cx| u.check(true, cx)).outline();
        let row = || div().flex().items_center().flex_wrap().gap_2();
        let text = |text: String| div().text_size(px(13.)).child(text);
        let danger = |message: String| setting_hint(message).text_color(rgb(tokens::DANGER_FG));
        let page = |release: &Release| {
            let url = release.page();
            Button::new("open-release")
                .small()
                .link()
                .label(tr::open_release_page())
                .on_click(move |_, _, cx| cx.open_url(&url))
        };
        let column = || div().flex().flex_col().gap(px(10.));
        match &updates.phase {
            Phase::Idle => row().child(check(tr::check_for_updates())),
            Phase::Checking => row().child(check(tr::checking_for_updates()).disabled(true)),
            Phase::Current => row()
                .child(check(tr::check_for_updates()))
                .child(setting_hint(tr::updates_up_to_date())),
            Phase::Updated => row()
                .child(check(tr::check_for_updates()))
                .child(setting_hint(tr::updated_to(deskpane_host::VERSION))),
            Phase::CheckFailed(error) => row()
                .child(check(tr::retry_update_check()))
                .child(danger(tr::update_check_failed().into()))
                .child(setting_hint(explain(error)))
                .child(
                    Button::new("open-releases")
                        .small()
                        .link()
                        .label(tr::open_release_page())
                        .on_click(|_, _, cx| cx.open_url(update::RELEASES)),
                ),
            Phase::Available(release) => column()
                .child(
                    row()
                        .child(text(tr::update_available(&release.version)))
                        .children(
                            release
                                .published
                                .map(|at| setting_hint(tr::released_at(format_date_time(at)))),
                        )
                        .child(page(release)),
                )
                .child(match &updates.blocked {
                    // Say it before the download, not after.
                    Some(error) => setting_hint(explain(error)),
                    None => column()
                        .child(row().child(
                            button("install-update", tr::update_and_restart(), |u, cx| u.install(cx))
                                .primary(),
                        ))
                        .child(setting_hint(tr::update_trust_hint()))
                        .when(updates.loses_permissions, |c| {
                            c.child(setting_hint(tr::update_permissions_hint()))
                        }),
                }),
            Phase::Downloading(release, done, total) => {
                let megabytes = |n: u64| n as f64 / 1e6;
                let part = total.map_or(0., |total| *done as f32 / total.max(1) as f32).min(1.);
                column()
                    .child(
                        row()
                            .child(text(tr::update_downloading(&release.version)))
                            .child(setting_hint(match total {
                                Some(total) => tr::update_progress(
                                    format!("{:.1}", megabytes(*done)),
                                    format!("{:.1}", megabytes(*total)),
                                ),
                                None => String::new(),
                            })),
                    )
                    .child(
                        div()
                            .id("update-progress")
                            .role(Role::ProgressIndicator)
                            .aria_label(tr::update_downloading(&release.version))
                            .aria_numeric_value(f64::from(part * 100.).round())
                            .h(px(6.))
                            .w_full()
                            .rounded(px(3.))
                            .bg(rgb(0xE4E4E7))
                            .overflow_hidden()
                            .child(div().h_full().w(relative(part)).bg(rgb(tokens::PRIMARY))),
                    )
                    .child(row().child(button("cancel-update", tr::cancel(), |u, cx| u.cancel(cx)).outline()))
            }
            Phase::Verifying(release) => row().child(text(tr::update_verifying(&release.version))),
            Phase::Installing(release) => row().child(text(tr::update_installing(&release.version))),
            Phase::Ready(release, _) => column()
                .child(text(tr::update_ready(&release.version)))
                .child(setting_hint(tr::update_interrupts()).text_color(rgb(tokens::WARNING_FG)))
                .child(
                    row()
                        .child(
                            button("install-now", tr::update_interrupt_now(), |u, cx| u.install_now(cx))
                                .primary(),
                        )
                        .child(button("cancel-update", tr::update_later(), |u, cx| u.cancel(cx)).outline()),
                ),
            Phase::Failed(release, error) => column()
                .child(danger(tr::update_install_failed(&release.version)))
                .child(setting_hint(explain(error)))
                .child(
                    row()
                        .child(
                            button("install-update", tr::retry_update_check(), |u, cx| u.install(cx))
                                .outline(),
                        )
                        .child(page(release)),
                ),
        }
    }

    pub(super) fn mcp_sidebar_banner(&self, cx: &Context<Self>) -> Option<Div> {
        let status = self.controller.read(cx).mcp.status_snapshot();
        let active_ops = status.activity.active_operations.len();
        if !status.policy.enabled && active_ops == 0 {
            return None;
        }
        Some(
            div()
                .mb(px(8.))
                .p(px(10.))
                .rounded(px(8.))
                .border_1()
                .border_color(rgb(tokens::BORDER))
                .bg(rgb(tokens::BG))
                .flex()
                .flex_col()
                .gap(px(8.))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .text_size(px(12.))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(rgb(tokens::FG))
                        .child(
                            div()
                                .size(px(7.))
                                .rounded(px(4.))
                                .bg(rgb(tokens::SUCCESS_BRIGHT)),
                        )
                        .child(tr::mcp_sidebar_active(active_ops)),
                )
                .child(
                    Button::new("sidebar-mcp-stop-all")
                        .label(tr::mcp_stop_all())
                        .xsmall()
                        .danger()
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.controller.update(cx, |ctrl, cx| ctrl.mcp_stop_all(cx));
                        })),
                ),
        )
    }

    fn mcp_card(&self, cx: &Context<Self>) -> Div {
        let ctrl = self.controller.read(cx);
        let status = ctrl.mcp.status_snapshot();
        let hosts: Vec<(String, String)> = ctrl
            .store_data
            .hosts
            .iter()
            .filter(|h| !crate::model::store::is_visit(&h.host_id))
            .map(|h| (h.host_id.clone(), h.host_name.clone()))
            .collect();

        let status_line = if !status.local_ipc_supported {
            setting_hint(tr::mcp_unsupported_platform())
        } else if status.policy.emergency_stopped {
            setting_hint(tr::mcp_emergency_stopped()).text_color(rgb(tokens::DANGER_FG))
        } else if status.policy.enabled && status.listening {
            setting_hint(tr::mcp_status_listening(status.socket_path.display()))
        } else {
            setting_hint(tr::mcp_status_off())
        };

        let mut card = settings_card()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(12.))
                    .child(section_title(LucideIcon::Shield, tr::mcp_section_title()))
                    .when(
                        status.policy.enabled
                            || !status.activity.active_operations.is_empty()
                            || !status.activity.connected_agents.is_empty(),
                        |row| {
                            row.child(
                                Button::new("mcp-stop-all")
                                    .label(tr::mcp_stop_all())
                                    .small()
                                    .danger()
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.controller
                                            .update(cx, |ctrl, cx| ctrl.mcp_stop_all(cx));
                                    })),
                            )
                        },
                    ),
            )
            .child(setting_switch_with_disabled(
                "local-mcp-enabled",
                tr::mcp_enable_label(),
                tr::mcp_enable_hint(),
                status.policy.enabled && status.local_ipc_supported,
                !status.local_ipc_supported || status.policy.unavailable.is_some(),
                cx.listener(|this, on: &bool, _, cx| {
                    let _ = this
                        .controller
                        .update(cx, |ctrl, cx| ctrl.set_mcp_enabled(*on, cx));
                }),
            ))
            .child(status_line)
            .when_some(status.policy.unavailable, |card, reason| {
                use crate::mcp::policy::PolicyUnavailable;
                match reason {
                    PolicyUnavailable::Waiting => card.child(setting_hint(tr::mcp_policy_waiting())),
                    PolicyUnavailable::Read => card.child(
                        setting_hint(tr::mcp_policy_read_failed()).text_color(rgb(tokens::DANGER_FG)),
                    ),
                    PolicyUnavailable::Invalid => card.child(
                        setting_hint(tr::mcp_policy_invalid()).text_color(rgb(tokens::DANGER_FG)),
                    ),
                    PolicyUnavailable::Closed => card,
                }
            })
            .when(status.policy.persistence_failed, |card| {
                card.child(setting_hint(tr::mcp_policy_save_failed()).text_color(rgb(tokens::DANGER_FG)))
            })
            .child(setting_hint(tr::mcp_activity_summary(
                status.activity.connected_agents.len(),
                status.activity.active_operations.len(),
            )))
            .when(!status.activity.active_operations.is_empty(), |card| {
                let mut ops = div().flex().flex_col().gap(px(4.));
                for op in status.activity.active_operations.iter().take(6) {
                    let target = match (&op.host_id, &op.session_id) {
                        (Some(h), Some(s)) => format!("{h} / {s}"),
                        (Some(h), None) => h.clone(),
                        _ => "-".to_string(),
                    };
                    ops = ops.child(setting_hint(format!(
                        "{} · {} · {}",
                        op.agent_id,
                        op.action.as_str(),
                        target
                    )));
                }
                card.child(ops)
            })
            .child(setting_hint(tr::mcp_scope_separation_note()));

        if status.policy.unavailable.is_some() {
            return card;
        }

        // Agent registration section
        let mut agents_box = div()
            .flex()
            .flex_col()
            .gap(px(8.))
            .child(
                div()
                    .text_size(px(13.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(tr::mcp_agents_heading()),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .child(div().flex_1().child(Input::new(&self.mcp_agent_input).small()))
                    .child(
                        Button::new("mcp-add-agent")
                            .label(tr::mcp_add_agent())
                            .small()
                            .outline()
                            .on_click(cx.listener(|this, _, window, cx| {
                                let raw = this.mcp_agent_input.read(cx).value().to_string();
                                let trimmed = raw.trim().to_string();
                                if !trimmed.is_empty()
                                    && this
                                        .controller
                                        .update(cx, |ctrl, cx| ctrl.mcp_register_agent(&trimmed, cx))
                                {
                                    this.mcp_agent_input
                                        .update(cx, |state, cx| state.set_value("", window, cx));
                                }
                            })),
                    ),
            );

        if status.policy.agents.is_empty() {
            agents_box = agents_box.child(setting_hint(tr::mcp_no_agents()));
        } else {
            for (agent_idx, agent) in status.policy.agents.iter().enumerate() {
                let agent_id = agent.agent_id.clone();
                let revoke_id = agent.agent_id.clone();
                let mut agent_block = div()
                    .p(px(10.))
                    .rounded(px(8.))
                    .border_1()
                    .border_color(rgb(tokens::BORDER))
                    .flex()
                    .flex_col()
                    .gap(px(8.))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(8.))
                            .child(
                                div()
                                    .text_size(px(13.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .child(agent.agent_id.clone()),
                            )
                            .child(
                                Button::new(("mcp-revoke-agent", agent_idx))
                                    .label(tr::mcp_revoke())
                                    .xsmall()
                                    .danger()
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        let id = revoke_id.clone();
                                        this.controller
                                            .update(cx, |ctrl, cx| ctrl.mcp_revoke_agent(&id, cx));
                                    })),
                            ),
                    );

                if hosts.is_empty() {
                    agent_block = agent_block.child(setting_hint(tr::mcp_no_paired_hosts()));
                } else {
                    agent_block = agent_block.child(setting_hint(tr::mcp_host_queries_label()));
                    for (host_idx, (host_id, host_name)) in hosts.iter().enumerate() {
                        let host_actions = [
                            (McpAction::QueryDevices, "list_devices"),
                            (McpAction::QuerySessions, "list_sessions"),
                            (McpAction::TerminalOpen, "terminal_open"),
                        ];
                        let mut host_row = div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap(px(6.))
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .child(host_name.clone()),
                            );
                        for (act_idx, (action, label)) in host_actions.into_iter().enumerate() {
                            let has_grant = status.policy.grants.iter().any(|g| {
                                g.agent_id == agent_id
                                    && g.host_id == *host_id
                                    && g.action == action
                                    && g.scope == GrantScope::Host
                            });
                            let aid = agent_id.clone();
                            let hid = host_id.clone();
                            let btn_id = agent_idx * 1000 + host_idx * 10 + act_idx;
                            host_row = host_row.child(
                                Button::new(("mcp-host-grant", btn_id))
                                    .label(label)
                                    .xsmall()
                                    .when(has_grant, |b| b.primary())
                                    .when(!has_grant, |b| b.outline())
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        let aid = aid.clone();
                                        let hid = hid.clone();
                                        this.controller.update(cx, |ctrl, cx| {
                                            ctrl.mcp_toggle_grant(
                                                &aid,
                                                &hid,
                                                action,
                                                GrantScope::Host,
                                                cx,
                                            );
                                        });
                                    })),
                            );
                        }
                        agent_block = agent_block.child(host_row);

                        let host_sessions: Vec<_> = status
                            .sessions
                            .iter()
                            .filter(|s| s.host_id == *host_id)
                            .collect();
                        if !host_sessions.is_empty() {
                            agent_block =
                                agent_block.child(setting_hint(tr::mcp_session_grants_label()));
                            for (sess_idx, session) in host_sessions.into_iter().enumerate() {
                                let session_actions = [
                                    (McpAction::TerminalRead, "terminal_read"),
                                    (McpAction::TerminalWrite, "terminal_write"),
                                    (McpAction::TerminalClose, "terminal_close"),
                                ];
                                let mut sess_row = div()
                                    .flex()
                                    .flex_wrap()
                                    .items_center()
                                    .gap(px(6.))
                                    .pl(px(12.))
                                    .child(
                                        div()
                                            .text_size(px(11.))
                                            .text_color(rgb(tokens::SECONDARY_FG))
                                            .child(format!(
                                                "{} ({})",
                                                session.session_id, session.status
                                            )),
                                    );
                                for (act_idx, (action, label)) in
                                    session_actions.into_iter().enumerate()
                                {
                                    let scope = GrantScope::Session {
                                        session_id: session.session_id.clone(),
                                    };
                                    let has_grant = status.policy.grants.iter().any(|g| {
                                        g.agent_id == agent_id
                                            && g.host_id == *host_id
                                            && g.action == action
                                            && g.scope == scope
                                    });
                                    let aid = agent_id.clone();
                                    let hid = host_id.clone();
                                    let scope_click = scope.clone();
                                    let btn_id = agent_idx * 100_000
                                        + host_idx * 1000
                                        + sess_idx * 10
                                        + act_idx;
                                    sess_row = sess_row.child(
                                        Button::new(("mcp-sess-grant", btn_id))
                                            .label(label)
                                            .xsmall()
                                            .when(has_grant, |b| b.primary())
                                            .when(!has_grant, |b| b.outline())
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                let aid = aid.clone();
                                                let hid = hid.clone();
                                                let sc = scope_click.clone();
                                                this.controller.update(cx, |ctrl, cx| {
                                                    ctrl.mcp_toggle_grant(
                                                        &aid, &hid, action, sc, cx,
                                                    );
                                                });
                                            })),
                                    );
                                }
                                agent_block = agent_block.child(sess_row);
                            }
                        } else {
                            agent_block =
                                agent_block.child(setting_hint(tr::mcp_no_terminal_sessions()));
                        }
                    }
                }

                agents_box = agents_box.child(agent_block);
            }
        }

        card = card.child(agents_box);

        // Redacted audit preview
        let mut audit_box = div().flex().flex_col().gap(px(4.)).child(
            div()
                .text_size(px(13.))
                .font_weight(FontWeight::SEMIBOLD)
                .child(tr::mcp_audit_heading()),
        );
        if status.recent_audit.is_empty() {
            audit_box = audit_box.child(setting_hint(tr::mcp_no_audit_entries()));
        } else {
            for record in status.recent_audit.iter().take(8) {
                audit_box = audit_box.child(setting_hint(format!(
                    "#{} · {} · {} · {} · {:?} ({})",
                    record.event_id,
                    record.caller_ref,
                    record.host_ref,
                    record.action,
                    record.outcome,
                    record.reason_code
                )));
            }
        }

        card.child(audit_box)
    }

    pub(super) fn render_app_settings(&self, cx: &Context<Self>) -> Div {
        div()
            .flex_1()
            .min_w_0()
            .h_full()
            .flex()
            .flex_col()
            .bg(rgb(tokens::BG))
            .child(
                div()
                    .h(px(56.))
                    .flex_shrink_0()
                    .border_b_1()
                    .border_color(rgb(tokens::BORDER))
                    .flex()
                    .items_center()
                    .justify_between()
                    .px(px(32.))
                    .child(
                        div()
                            .text_size(px(18.))
                            .font_weight(FontWeight::BOLD)
                            .child(tr::app_settings()),
                    )
                    .child(
                        Button::new("app-settings-home")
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
                    .id("app-settings-scroll")
                    .min_h_0()
                    .overflow_y_scroll()
                    .flex_1()
                    .px(px(32.))
                    .py(px(24.))
                    .flex()
                    .flex_col()
                    .gap(px(20.))
                    .child(self.language_card(cx))
                    .child(self.privacy_card(cx))
                    .child(self.mcp_card(cx))
                    .child(self.about_card(cx)),
            )
    }
}
