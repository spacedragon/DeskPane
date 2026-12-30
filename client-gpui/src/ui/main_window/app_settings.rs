use super::*;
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
                    .child(self.about_card(cx)),
            )
    }
}
