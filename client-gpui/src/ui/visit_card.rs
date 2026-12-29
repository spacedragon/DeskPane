//! What both windows show when a visitor has the desktop, and when a
//! temporary visit has no connection.
use deskpane_i18n as tr;
use gpui_kit::component::{
    Sizable as _,
    button::{Button, ButtonVariants as _},
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::{controller::visits::Panel, theme::tokens};

pub(super) type Action<V> = fn(&mut V, &mut Context<V>);

pub(super) struct Actions<V> {
    pub cancel: Action<V>,
    /// With the connection that the question is about.
    pub take_over: fn(&mut V, u64, &mut Context<V>),
    pub end: Action<V>,
    /// Ends the automatic reconnects.
    pub stop: Action<V>,
    pub reconnect: Action<V>,
}

pub(super) fn button<V: 'static>(
    id: &'static str,
    label: &'static str,
    action: Action<V>,
    cx: &Context<V>,
) -> Button {
    Button::new(id)
        .label(label)
        .small()
        .on_click(cx.listener(move |view, _, _, cx| action(view, cx)))
}

fn line(text: impl Into<SharedString>) -> Div {
    div().text_size(px(13.)).text_color(rgb(tokens::SECONDARY_FG)).child(text.into())
}

pub(super) fn card<V: 'static>(panel: &Panel, actions: Actions<V>, cx: &Context<V>) -> Stateful<Div> {
    let (title, text, problem) = match panel {
        Panel::TakeOver { host, name, .. } => {
            (tr::guest_has_desktop(name, host), tr::take_over_effect().into(), None)
        }
        Panel::Visit { title, text, problem, .. } => (title.clone(), text.clone(), problem.clone()),
    };
    let buttons = match panel {
        Panel::TakeOver { request, .. } => vec![
            button("leave-guest", tr::cancel(), actions.cancel, cx).outline(),
            Button::new("take-over")
                .label(tr::take_over())
                .small()
                .primary()
                .on_click(cx.listener({
                    let (take_over, request) = (actions.take_over, *request);
                    move |view, _, _, cx| take_over(view, request, cx)
                })),
        ],
        Panel::Visit { over: true, .. } => {
            vec![button("close-visit", tr::close(), actions.end, cx).outline()]
        }
        Panel::Visit { waiting: true, .. } => vec![
            button("stop-visit-retry", tr::stop_retrying(), actions.stop, cx).outline(),
            button("reconnect-visit", tr::reconnect_now(), actions.reconnect, cx).primary(),
        ],
        Panel::Visit { .. } => vec![
            button("end-visit", tr::end_visit(), actions.end, cx).outline(),
            button("reconnect-visit", tr::reconnect(), actions.reconnect, cx).primary(),
        ],
    };
    div()
        .id("visit-card")
        .role(Role::AlertDialog)
        .aria_label(title.clone())
        .aria_description(text.clone())
        .occlude()
        .w(px(420.))
        .p(px(22.))
        .rounded(px(12.))
        .bg(rgb(tokens::BG))
        .text_color(rgb(tokens::FG))
        .border_1()
        .border_color(rgb(tokens::BORDER))
        .shadow_xl()
        .flex()
        .flex_col()
        .gap(px(12.))
        .child(div().text_size(px(16.)).font_weight(FontWeight::SEMIBOLD).child(title))
        .child(line(text))
        .when_some(problem, |card, problem| {
            card.child(line(problem).text_color(rgb(tokens::DANGER_FG)))
        })
        .child(div().flex().justify_end().gap(px(8.)).pt(px(4.)).children(buttons))
}
