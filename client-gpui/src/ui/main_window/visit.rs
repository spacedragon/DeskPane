//! A temporary visit has no settings, files or terminal. The main window
//! shows only its state, how long it can return, and how to end it.
use super::*;
use crate::{
    model::store::is_visit,
    ui::{
        controller::visits::Panel,
        visit_card::{self, Actions, button},
    },
};

impl MainWindowView {
    pub(super) const VISIT: Actions<Self> = Actions {
        cancel: |view, cx| view.controller.update(cx, |ctrl, cx| ctrl.leave_guest(cx)),
        take_over: |view, request, cx| {
            view.controller.update(cx, |ctrl, cx| ctrl.take_over(request, cx));
        },
        end: |view, cx| view.with_visit(cx, |ctrl, id, cx| ctrl.end_visit(id, cx)),
        stop: |view, cx| {
            view.controller.update(cx, |ctrl, cx| {
                ctrl.stop_waiting();
                cx.notify();
            });
        },
        reconnect: |view, cx| view.with_visit(cx, |ctrl, id, cx| ctrl.reconnect_visit(id, cx)),
    };

    fn with_visit(
        &mut self,
        cx: &mut Context<Self>,
        act: fn(&mut AppController, &str, &mut Context<AppController>),
    ) {
        self.controller.update(cx, |ctrl, cx| {
            if let Some(id) = ctrl.selected_host_id.clone().filter(|id| is_visit(id)) {
                act(ctrl, &id, cx);
            }
        });
        cx.notify();
    }

    pub(super) fn visit_selected(&self, cx: &App) -> bool {
        self.nav.shows_device()
            && self.controller.read(cx).selected_host_id.as_deref().is_some_and(is_visit)
    }

    pub(super) fn render_visit(&self, cx: &Context<Self>) -> Option<Div> {
        let ctrl = self.controller.read(cx);
        let host = ctrl.selected_host()?;
        let id = &host.host_id;
        let connected = ctrl.is_host_connected_for(id);
        let panel = ctrl.visit_panel(id)?;
        // Dials of a second are no reason to change what is shown.
        let waiting = matches!(panel, Panel::Visit { waiting: true, .. });
        let content = if connected || (ctrl.is_host_connecting_for(id) && !waiting) {
            div()
                .flex()
                .flex_col()
                .items_center()
                .gap(px(16.))
                .child(
                    div()
                        .text_size(px(14.))
                        .text_color(rgb(tokens::SECONDARY_FG))
                        .child(if connected { tr::visit_not_saved() } else { tr::connecting() }),
                )
                .child(
                    div()
                        .flex()
                        .gap(px(8.))
                        .child(button("end-visit", tr::end_visit(), Self::VISIT.end, cx).outline())
                        .when(ctrl.session_window.is_some(), |row| {
                            row.child(
                                button(
                                    "return-session",
                                    tr::return_session(),
                                    |view, cx| {
                                        view.controller.update(cx, |ctrl, cx| {
                                            ctrl.focus_session_window(cx);
                                        })
                                    },
                                    cx,
                                )
                                .primary(),
                            )
                        }),
                )
                .into_any_element()
        } else {
            visit_card::card(&panel, Self::VISIT, cx).into_any_element()
        };
        Some(
            div()
                .flex_1()
                .min_w_0()
                .h_full()
                .flex()
                .flex_col()
                .child(
                    div()
                        .h(px(56.))
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .gap(px(12.))
                        .px(px(32.))
                        .child(visit_tag())
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .text_size(px(18.))
                                .font_weight(FontWeight::BOLD)
                                .child(host.host_name.clone()),
                        ),
                )
                .child(div().flex_1().flex().items_center().justify_center().child(content)),
        )
    }

    pub(super) fn visit_row(
        &self,
        host: &PairedHostRecord,
        selected: bool,
        cx: &Context<Self>,
    ) -> Stateful<Div> {
        let id = host.host_id.clone();
        div()
            .id(SharedString::from(format!("sidebar-{id}")))
            .role(Role::Button)
            .aria_label(host.host_name.clone())
            .aria_description(tr::visit_tag())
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
                row.bg(rgb(tokens::LIST_ACTIVE)).font_weight(FontWeight::SEMIBOLD)
            })
            .hover(|row| row.bg(rgb(tokens::LIST_ACTIVE)))
            .on_click(cx.listener(move |view, _, _, cx| view.select_device(id.clone(), cx)))
            .child(Icon::new(LucideIcon::Monitor).size(px(16.)))
            .child(div().flex_1().min_w_0().truncate().child(host.host_name.clone()))
            .child(visit_tag())
    }
}

fn visit_tag() -> Div {
    div()
        .flex_shrink_0()
        .px(px(6.))
        .rounded(px(4.))
        .bg(rgb(tokens::CONTROL_TAG_BG))
        .text_color(rgb(tokens::CONTROL_TAG_FG))
        .text_size(px(11.))
        .font_weight(FontWeight::NORMAL)
        .child(tr::visit_tag())
}
