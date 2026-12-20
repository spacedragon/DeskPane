use super::*;
use crate::transport::client::shared_runtime;
use crate::ui::updates;

pub(super) fn sidebar_entry<V: 'static>(
    selected: bool,
    cx: &Context<V>,
    activate: fn(&mut V, &mut Context<V>),
) -> Stateful<Div> {
    div()
        .id("app-settings")
        .role(Role::Button)
        .aria_label(tr::app_settings())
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
        .child(tr::app_settings())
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
                (&self.pair_ticket_input, tr::paste_ticket()),
                (&self.pair_addr_input, tr::address_hint()),
                (&self.pair_code_input, tr::pairing_code_hint()),
                (&self.pair_fp_input, tr::fingerprint_hint()),
            ] {
                input.update(cx, |state, cx| state.set_placeholder(hint, window, cx));
            }
        }
        cx.notify();
    }

    fn check_updates(&mut self, cx: &mut Context<Self>) {
        if self.update == Update::Checking {
            return;
        }
        self.update = Update::Checking;
        cx.notify();
        let task = shared_runtime().spawn(updates::check());
        cx.spawn(async move |this, cx| {
            let result = task.await.unwrap_or(Update::Failed);
            let _ = this.update(cx, |view, cx| {
                view.update = result;
                cx.notify();
            });
        })
        .detach();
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
        let on = self.controller.read(cx).keeps_last_picture();
        settings_card()
            .child(section_title(LucideIcon::Image, tr::privacy()))
            .child(setting_switch(
                "keep-last-picture",
                tr::keep_last_picture(),
                tr::keep_last_picture_hint(),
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
        let label = match self.update {
            Update::Failed => tr::retry_update_check(),
            Update::Checking => tr::checking_for_updates(),
            _ => tr::check_for_updates(),
        };
        let row = div().flex().items_center().flex_wrap().gap_2().child(
            Button::new("check-updates")
                .label(label)
                .small()
                .outline()
                .disabled(self.update == Update::Checking)
                .on_click(cx.listener(|this, _, _, cx| this.check_updates(cx))),
        );
        settings_card()
            .child(
                section_title(LucideIcon::Info, tr::about_deskpane())
                    .child(setting_hint(tr::app_version(deskpane_host::VERSION))),
            )
            .child(match &self.update {
                Update::Idle | Update::Checking => row,
                Update::Current => row.child(setting_hint(tr::updates_up_to_date())),
                Update::Failed => row.child(
                    setting_hint(tr::update_check_failed()).text_color(rgb(tokens::DANGER_FG)),
                ),
                Update::Available(version) => row
                    .child(setting_hint(tr::update_available(version)))
                    .child(
                        Button::new("open-releases")
                            .small()
                            .link()
                            .label(tr::open_release_page())
                            .on_click(|_, _, cx| cx.open_url(updates::RELEASES)),
                    ),
            })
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
