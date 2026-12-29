//! The dialog "Pair a new Host". Three ways to name a Host share one code.
mod paste;
#[cfg(test)]
mod tests;

use super::*;
use crate::{
    model::{pending::Place, store::normalize_fingerprint},
    transport::code::{Failure, Plan, Unconfirmed, Way, is_old_code},
    ui::{controller::visits::{CodeAnswered, DialogOver}, visit_card},
};
use std::collections::HashSet;

use deskpane_code::{Code, Number};
use deskpane_iroh::EndpointId;
use paste::{pasted_codes, pasted_pairing};
use zeroize::Zeroizing;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Method {
    Nearby,
    Number,
    Address,
}

/// Where the dialog shows an error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Field {
    Nearby,
    Number,
    Address,
    Code,
    Fingerprint,
    General,
}

type Problem = (Field, String);

pub(super) struct Pairing {
    pub(super) open: bool,
    method: Method,
    pub(super) nearby: Option<EndpointId>,
    number: Entity<InputState>,
    address: Entity<InputState>,
    port: Entity<InputState>,
    code: Entity<InputState>,
    fingerprint: Entity<InputState>,
    /// The attempt that the user wants to finish.
    retry: Option<Unconfirmed>,
    /// Found here, before anything was sent.
    problem: Option<Problem>,
    /// Addresses that answered like an older Host. Whoever answers there may
    /// only want the six digits, so they need the fingerprint as well.
    outdated: HashSet<(String, u16)>,
    /// The form that the last error belongs to.
    submitted: Zeroizing<String>,
    _subscriptions: Vec<Subscription>,
}

/// What to do with a complete form.
enum Submission {
    Code(Plan),
    /// The dialog of older versions: nearby approval or six digits.
    Old { address: String, port: u16, code: Option<String>, pin: Option<String> },
}

fn short_key(key: &str) -> String {
    match (key.get(..4), key.get(key.len().saturating_sub(4)..)) {
        (Some(start), Some(end)) => format!("{start}…{end}"),
        _ => key.into(),
    }
}

/// What tells one unfinished attempt from another.
fn place_label(place: &Place) -> String {
    match place {
        Place::Quic(_) => place.identity().map(|key| short_key(&key)).unwrap_or_default(),
        Place::Tls { host, port, .. } => format!("{host}:{port}"),
    }
}

/// `method` is `None` when an earlier attempt was repeated.
fn explain(failure: &Failure, method: Option<Method>, unfinished: bool) -> Problem {
    let (field, text) = match failure {
        Failure::NumberUnknown => (Field::Number, tr::number_unknown()),
        Failure::DirectoryUnavailable => (Field::Number, tr::directory_silent()),
        Failure::NoAnswer | Failure::Unfinished(_) => (Field::General, tr::host_silent()),
        Failure::AddressUnreachable => (Field::Address, tr::address_silent()),
        Failure::UdpSilent(port) => return (Field::Address, tr::udp_silent(port)),
        Failure::NoEndpoint => (Field::Address, tr::host_without_endpoint()),
        Failure::DirectRequired => (Field::Code, tr::visit_needs_udp()),
        Failure::DirectUnclear => (Field::Code, tr::visit_needs_udp_unclear()),
        // Nobody has looked at the code yet.
        Failure::NotAdmitted => match method {
            Some(Method::Nearby) => (Field::General, tr::not_admitted_nearby()),
            Some(Method::Number) => (Field::Number, tr::not_admitted_number()),
            Some(Method::Address) => (Field::Address, tr::not_admitted_address()),
            None => (Field::General, tr::not_admitted_retry()),
        },
        Failure::WrongCode => (Field::Code, tr::code_wrong()),
        Failure::WrongRetryCode => (Field::Code, tr::retry_code_wrong()),
        Failure::CodeUsed if unfinished => (Field::Code, tr::code_used_retry()),
        Failure::CodeUsed => (Field::Code, tr::code_used()),
        Failure::Busy => (Field::General, tr::host_busy()),
        Failure::Full => (Field::General, tr::host_full()),
        Failure::NotCompleted => (Field::General, tr::pairing_not_completed()),
        Failure::RetryUnknown => (Field::General, tr::retry_unknown()),
        // Six digits are not accepted for an announced key, which nobody checked.
        Failure::OldHost => match method {
            Some(Method::Nearby) => (Field::Code, tr::host_outdated_nearby()),
            Some(Method::Address) => (Field::Code, tr::host_outdated_address()),
            // No six digits work with a short number.
            Some(Method::Number) => (Field::Number, tr::host_outdated()),
            None => (Field::General, tr::host_outdated()),
        },
        Failure::OldCode => (Field::Code, tr::code_for_old_clients()),
        Failure::Other(text) => return (Field::General, text.clone()),
    };
    (field, text.into())
}

fn hint(text: impl Into<SharedString>) -> Div {
    div().text_size(px(12.)).text_color(rgb(tokens::MUTED_FG)).child(text.into())
}

fn alert(text: String) -> Stateful<Div> {
    div()
        .id("pairing-error")
        .role(Role::Alert)
        .aria_label(text.clone())
        .text_size(px(12.))
        .text_color(rgb(tokens::DANGER_FG))
        .child(text)
}

impl Pairing {
    pub(super) fn new(
        controller: &Entity<AppController>,
        window: &mut Window,
        cx: &mut Context<MainWindowView>,
    ) -> Self {
        let mut input = |hint: &'static str| {
            cx.new(|cx| InputState::new(window, cx).placeholder(hint))
        };
        let number = input("482 913 053");
        let address = input(tr::address_hint());
        let code = input("K7Q-2MX");
        let fingerprint = input(tr::fingerprint_hint());
        let port = cx.new(|cx| {
            InputState::new(window, cx).placeholder("39450").default_value("39450")
        });
        let mut subscriptions: Vec<_> = [&number, &address, &port, &code, &fingerprint]
            .into_iter()
            .map(|input| cx.subscribe_in(input, window, MainWindowView::pairing_input))
            .collect();
        subscriptions.push(cx.subscribe_in(controller, window, MainWindowView::code_answered));
        subscriptions.push(cx.subscribe_in(controller, window, MainWindowView::dialog_over));
        subscriptions.push(cx.subscribe_in(controller, window, MainWindowView::unpaired));
        Self {
            open: false,
            method: Method::Nearby,
            nearby: None,
            number,
            address,
            port,
            code,
            fingerprint,
            retry: None,
            problem: None,
            outdated: Default::default(),
            submitted: Default::default(),
            _subscriptions: subscriptions,
        }
    }

    pub(super) fn hints(&self) -> [(&Entity<InputState>, &'static str); 2] {
        [(&self.address, tr::address_hint()), (&self.fingerprint, tr::fingerprint_hint())]
    }
}

impl MainWindowView {
    pub(super) fn open_pair_modal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.unpair.is_some() {
            return;
        }
        self.popover = OpenPopover::None;
        self.pairing.open = true;
        self.pairing.nearby = None;
        self.controller.update(cx, |ctrl, cx| ctrl.refresh_unfinished(cx));
        self.pairing_method(Method::Nearby, window, cx);
    }

    fn close_pair_modal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.controller.update(cx, |ctrl, _| ctrl.cancel_pairing());
        self.pairing.open = false;
        self.pairing.submitted = Default::default();
        self.pairing.retry = None;
        self.pairing.problem = None;
        for input in [&self.pairing.number, &self.pairing.code] {
            input.update(cx, |input, cx| input.set_value("", window, cx));
        }
        cx.notify();
    }

    fn pairing_method(&mut self, method: Method, window: &mut Window, cx: &mut Context<Self>) {
        self.pairing.method = method;
        self.pairing.retry = None;
        self.forget_problem(cx);
        let first = match method {
            Method::Nearby => Field::Code,
            Method::Number => Field::Number,
            Method::Address => Field::Address,
        };
        self.focus_field(first, window, cx);
        cx.notify();
    }

    /// The last result does not belong to what the form shows from now on.
    fn forget_problem(&mut self, cx: &mut Context<Self>) {
        self.pairing.problem = None;
        self.controller.update(cx, |ctrl, _| {
            ctrl.code_failure = None;
            ctrl.pairing_status = None;
        });
    }

    fn focus_field(&self, field: Field, window: &mut Window, cx: &mut Context<Self>) {
        let input = match field {
            Field::Number => &self.pairing.number,
            Field::Address => &self.pairing.address,
            Field::Code => &self.pairing.code,
            Field::Fingerprint => &self.pairing.fingerprint,
            Field::Nearby | Field::General => return,
        };
        input.update(cx, |input, cx| input.focus(window, cx));
    }

    fn typed(&self, input: &Entity<InputState>, cx: &App) -> String {
        input.read(cx).value().trim().to_string()
    }

    fn typed_address(&self, cx: &App) -> (String, u16) {
        let port = self.typed(&self.pairing.port, cx).parse().unwrap_or(0);
        (self.typed(&self.pairing.address, cx).to_lowercase(), port)
    }

    /// Whether the address in the form has just answered like an older Host.
    fn is_outdated(&self, cx: &App) -> bool {
        self.pairing.outdated.contains(&self.typed_address(cx))
    }

    fn form_text(&self, cx: &App) -> Zeroizing<String> {
        let Pairing { number, address, port, code, fingerprint, .. } = &self.pairing;
        let values = [number, address, port, code, fingerprint].map(|input| input.read(cx).value());
        Zeroizing::new(values.join("\n"))
    }

    fn pairing_input(
        &mut self,
        input: &Entity<InputState>,
        event: &InputEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            InputEvent::Change => {
                self.fill_pasted(input, window, cx);
                // Some input methods send an unchanged Change after PressEnter.
                if self.form_text(cx) != self.pairing.submitted {
                    self.forget_problem(cx);
                }
                cx.notify();
            }
            InputEvent::PressEnter { .. } => {
                if *input != self.pairing.code && self.typed(&self.pairing.code, cx).is_empty() {
                    self.focus_field(Field::Code, window, cx);
                } else {
                    self.submit_pairing(false, window, cx);
                }
            }
            _ => {}
        }
    }

    /// Number and code pasted into either field fill both.
    fn fill_pasted(
        &mut self,
        input: &Entity<InputState>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Pairing { number, code, .. } = &self.pairing;
        if input != number && input != code {
            return;
        }
        let (number, code) = (number.clone(), code.clone());
        let text = Zeroizing::new(input.read(cx).value().to_string());
        let mut set = |input: &Entity<InputState>, text: &str| {
            let text = text.to_owned();
            input.update(cx, |input, cx| input.set_value(text, window, cx));
        };
        if let Some((digits, secret)) = pasted_codes(&text) {
            set(&number, &digits.grouped());
            set(&code, &secret);
            self.pairing.method = Method::Number;
            // They name a Host, which need not be that of the earlier attempt.
            self.pairing.retry = None;
            self.focus_field(Field::Code, window, cx);
        } else if let Some(old) = pasted_pairing(&text).filter(|_| *input == number) {
            set(&code, &old.code);
        }
    }

    /// Checks everything that needs no network.
    fn pairing_form(&self, approval: bool, code: &str, cx: &App) -> Result<Submission, Problem> {
        let form = &self.pairing;
        let wrong = |field, text: &str| (field, text.to_owned());
        let valid = Code::parse(code).is_ok();
        let old = is_old_code(code);
        let digits = || code.replace([' ', '-'], "");
        if let Some(lost) = &form.retry {
            return match (code.is_empty(), valid) {
                (true, _) => Err(wrong(Field::Code, tr::retry_code_needed())),
                (_, false) => Err(wrong(Field::Code, tr::retry_code_wrong())),
                _ => Ok(Submission::Code(Plan::Retry(Box::new(lost.clone())))),
            };
        }
        let way = match form.method {
            Method::Nearby => {
                let host = form.nearby.and_then(|id| Some((id, self.lan_hosts.get(&id)?)));
                let (id, host) =
                    host.ok_or_else(|| wrong(Field::Nearby, tr::approval_choose()))?;
                let address = format!("{}{}", deskpane_iroh::PREFIX, host.ticket);
                if approval {
                    let pin = Some(id.to_string());
                    return Ok(Submission::Old { address, port: 0, code: None, pin });
                }
                if old {
                    // The Host tells which text fits. The digits are not sent.
                    return Ok(Submission::Code(Plan::New(Way::Nearby(address))));
                }
                Way::Nearby(address)
            }
            Method::Number => {
                let text = self.typed(&form.number, cx);
                if let Some(info) = pasted_pairing(&text) {
                    // The code field shows the digits, and they can be edited.
                    if !old {
                        return Err(wrong(Field::Code, tr::enter_six_digits()));
                    }
                    return Ok(Submission::Old {
                        address: info.address,
                        port: info.port,
                        code: Some(digits()),
                        pin: Some(info.pin),
                    });
                }
                if let Ok(peer) = deskpane_iroh::parse_ticket(&text) {
                    if !old {
                        return Err(wrong(Field::Code, tr::enter_six_digits()));
                    }
                    let address = format!("{}{text}", deskpane_iroh::PREFIX);
                    let pin = Some(peer.id.to_string());
                    return Ok(Submission::Old { address, port: 0, code: Some(digits()), pin });
                }
                if Code::parse(&text).is_ok() {
                    return Err(wrong(Field::Number, tr::number_is_code()));
                }
                let number = Number::parse(&text)
                    .map_err(|_| wrong(Field::Number, tr::number_invalid()))?;
                if old {
                    return Err(wrong(Field::Code, tr::code_for_old_clients()));
                }
                Way::Number(number)
            }
            Method::Address => {
                let (host, port) = self.typed_address(cx);
                if port == 0 || host.is_empty() || host.starts_with(deskpane_iroh::PREFIX) {
                    return Err(wrong(Field::Address, tr::invalid_address()));
                }
                if old {
                    let pin = Some(self.typed(&form.fingerprint, cx)).filter(|pin| !pin.is_empty());
                    let whole = pin.as_ref().is_some_and(|pin| normalize_fingerprint(pin).len() == 64);
                    if !whole && self.is_outdated(cx) {
                        return Err(wrong(Field::Fingerprint, tr::fingerprint_needed()));
                    }
                    return Ok(Submission::Old { address: host, port, code: Some(digits()), pin });
                }
                Way::Address { host, port }
            }
        };
        if !valid {
            return Err(wrong(Field::Code, tr::code_wrong()));
        }
        Ok(Submission::Code(Plan::New(way)))
    }

    fn submit_pairing(&mut self, approval: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.controller.read(cx).pairing_in_progress {
            return;
        }
        self.forget_problem(cx);
        self.pairing.submitted = self.form_text(cx);
        // The Host may have dropped the result since the last look at the list.
        self.controller.update(cx, |ctrl, cx| ctrl.expire_unfinished(cx));
        if self.retry_is_over(cx) {
            self.pairing.retry = None;
            self.pairing.problem = Some((Field::General, tr::retry_unknown().into()));
            return cx.notify();
        }
        let code = Zeroizing::new(self.typed(&self.pairing.code, cx));
        match self.pairing_form(approval, &code, cx) {
            Err((field, text)) => {
                self.focus_field(field, window, cx);
                self.pairing.problem = Some((field, text));
            }
            Ok(submission) => self.controller.update(cx, |ctrl, cx| {
                match submission {
                    Submission::Code(plan) => ctrl.connect_with_code(plan, code),
                    Submission::Old { address, port, code, pin } => {
                        ctrl.start_pairing(address, port, code, pin)
                    }
                }
                cx.notify();
            }),
        }
        cx.notify();
    }

    fn code_answered(
        &mut self,
        _: &Entity<AppController>,
        event: &CodeAnswered,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.pairing.open {
            return;
        }
        if event.opening {
            self.close_pair_modal(window, cx);
            return;
        }
        let old = matches!(self.controller.read(cx).code_failure, Some(Failure::OldHost));
        if old && self.pairing.retry.is_none() && self.pairing.method == Method::Address {
            // The form is locked during a request, so it still shows the address.
            let address = self.typed_address(cx);
            self.pairing.outdated.insert(address);
        }
        // The attempt may be gone, or may have become a new one.
        if self.retry_is_over(cx) {
            self.pairing.retry = None;
        }
        // The pairing could not be saved here. The same code repeats it.
        let unsaved = matches!(self.controller.read(cx).pairing_status, Some(Err(_)));
        match self.pairing_problem(cx) {
            Some((field, _)) => self.focus_field(field, window, cx),
            None if unsaved => {}
            None => {
                self.pairing.code.update(cx, |code, cx| code.set_value("", window, cx));
            }
        }
        cx.notify();
    }

    fn retry_is_over(&self, cx: &App) -> bool {
        let list = self.controller.read(cx).unfinished();
        let is_offered = |lost: &Unconfirmed| list.iter().any(|entry| entry.attempt == lost.attempt);
        self.pairing.retry.as_ref().is_some_and(|lost| !is_offered(lost))
    }

    fn dialog_over(
        &mut self,
        _: &Entity<AppController>,
        event: &DialogOver,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            DialogOver::WindowHidden => self.close_pair_modal(window, cx),
            DialogOver::AttemptExpired if self.retry_is_over(cx) => {
                self.pairing.retry = None;
                self.pairing.problem = Some((Field::General, tr::retry_unknown().into()));
            }
            DialogOver::AttemptExpired => {}
        }
        cx.notify();
    }

    fn pairing_problem(&self, cx: &App) -> Option<Problem> {
        let ctrl = self.controller.read(cx);
        self.pairing.problem.clone().or_else(|| {
            let failure = ctrl.code_failure.as_ref()?;
            let method = self.pairing.retry.is_none().then_some(self.pairing.method);
            Some(explain(failure, method, !ctrl.unfinished().is_empty()))
        })
    }

    fn retry_pairing(&mut self, lost: Unconfirmed, window: &mut Window, cx: &mut Context<Self>) {
        self.pairing.retry = Some(lost);
        if self.typed(&self.pairing.code, cx).is_empty() {
            self.forget_problem(cx);
            self.focus_field(Field::Code, window, cx);
            cx.notify();
        } else {
            self.submit_pairing(false, window, cx);
        }
    }

    /// Locked during a request, so that its answer belongs to what is shown.
    fn pairing_field(&self, label: &'static str, input: &Entity<InputState>, cx: &App) -> Div {
        let busy = self.controller.read(cx).pairing_in_progress;
        div()
            .flex()
            .flex_col()
            .gap(px(4.))
            .child(hint(label))
            .child(Input::new(input).small().disabled(busy))
    }

    fn render_unfinished(&self, busy: bool, cx: &Context<Self>) -> Vec<Div> {
        if self.pairing.retry.is_some() {
            return Vec::new();
        }
        let list = self.controller.read(cx).unfinished();
        list.iter()
            .enumerate()
            .map(|(index, lost)| {
                let key = place_label(&lost.place);
                let lost = lost.clone();
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(8.))
                    .px(px(10.))
                    .py(px(8.))
                    .rounded(px(6.))
                    .bg(rgb(tokens::WARNING_BG))
                    .text_color(rgb(tokens::WARNING_FG))
                    .text_size(px(12.))
                    // Long texts wrap, so the button stays inside.
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(format!("{} · {key}", tr::last_connection_unfinished())),
                    )
                    .child(
                        Button::new(("retry-pairing", index))
                            .label(tr::retry_last_connection())
                            .outline()
                            .xsmall()
                            .flex_none()
                            .disabled(busy)
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.retry_pairing(lost.clone(), window, cx);
                            })),
                    )
            })
            .collect()
    }

    fn render_nearby_choice(&self, busy: bool, cx: &Context<Self>) -> Stateful<Div> {
        div()
            .id("lan-hosts")
            .role(Role::RadioGroup)
            .aria_label(tr::discover())
            .flex()
            .flex_col()
            .gap(px(2.))
            .max_h(px(135.))
            .overflow_y_scroll()
            .when(self.lan_hosts.is_empty(), |list| {
                let text = self.lan_error.clone();
                list.child(hint(text.unwrap_or_else(|| tr::discovering().into())))
            })
            .children(self.lan_hosts.iter().map(|(&id, host)| {
                let selected = self.pairing.nearby == Some(id);
                let name = match host.name.trim() {
                    "" => tr::unnamed_device().to_string(),
                    name => name.to_string(),
                };
                let key = short_key(&id.to_string());
                div()
                    .id(SharedString::from(id.to_string()))
                    .role(Role::RadioButton)
                    .aria_label(format!("{name} {key}"))
                    .aria_selected(selected)
                    .tab_index(0)
                    .focus_visible(|row| row.bg(rgb(tokens::CONTROL_TAG_BG)))
                    .flex_shrink_0()
                    .h(px(32.))
                    .px(px(8.))
                    .rounded(px(6.))
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .text_size(px(13.))
                    .when(selected, |row| row.bg(rgb(tokens::PRIMARY_SOFT_BG)))
                    .when(!busy, |row| {
                        row.cursor_pointer()
                            .hover(|row| row.bg(rgb(tokens::LIST_ACTIVE)))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.pairing.nearby = Some(id);
                                this.forget_problem(cx);
                                this.focus_field(Field::Code, window, cx);
                                cx.notify();
                            }))
                    })
                    .child(
                        div()
                            .size(px(14.))
                            .flex_shrink_0()
                            .rounded_full()
                            .border_1()
                            .border_color(rgb(if selected { tokens::PRIMARY } else { tokens::MUTED_FG }))
                            .flex()
                            .items_center()
                            .justify_center()
                            .when(selected, |dot| {
                                dot.child(div().size(px(8.)).rounded_full().bg(rgb(tokens::PRIMARY)))
                            }),
                    )
                    .child(div().flex_1().min_w_0().truncate().child(name))
                    .child(hint(key).flex_shrink_0())
            }))
    }

    fn render_approval(&self, busy: bool, cx: &Context<Self>) -> Div {
        let host = self.pairing.nearby.and_then(|id| self.lan_hosts.get(&id));
        let elsewhere = host.is_some_and(|host| !host.nearby);
        div()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(12.))
            .pt(px(10.))
            .border_t_1()
            .border_color(rgb(tokens::BORDER))
            .child(
                hint(if elsewhere { tr::approval_other_network() } else { tr::approval_hint() })
                    .flex_1()
                    .min_w_0(),
            )
            .child(
                Button::new("btn-request-approval")
                    .label(tr::request_approval())
                    .outline()
                    .small()
                    .disabled(busy || elsewhere || host.is_none())
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.submit_pairing(true, window, cx);
                    })),
            )
    }

    pub(super) fn render_pair_modal(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if !self.pairing.open {
            return None;
        }
        let form = &self.pairing;
        let ctrl = self.controller.read(cx);
        let busy = ctrl.pairing_in_progress;
        let status = ctrl.pairing_status.clone();
        let mut problem = self.pairing_problem(cx);
        let mut under = |field: Field| {
            problem.take_if(|(at, _)| *at == field).map(|(_, text)| alert(text))
        };
        let retry = form.retry.as_ref();
        let method = retry.is_none().then_some(form.method);
        let outdated = method == Some(Method::Address) && self.is_outdated(cx);
        let old = method == Some(Method::Address) && is_old_code(&self.typed(&form.code, cx));

        let tabs = [
            (Method::Nearby, tr::discover()),
            (Method::Number, tr::short_number()),
            (Method::Address, tr::manual_ip()),
        ]
        .map(|(tab, label)| {
            Button::new(label)
                .label(label)
                .small()
                .disabled(busy)
                .map(|b| if method == Some(tab) { b.primary() } else { b.outline() })
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.pairing_method(tab, window, cx);
                }))
        });
        let body = div()
            .id("pair-dialog")
            .role(Role::Dialog)
            .aria_label(tr::pair_host())
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                if event.keystroke.key == "escape" {
                    cx.stop_propagation();
                    this.close_pair_modal(window, cx);
                }
            }))
            .w(px(440.))
            .p(px(24.))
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
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_size(px(16.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(tr::pair_host()),
                    )
                    .child(
                        Button::new("btn-close-pair")
                            .accessibility_label(tr::close())
                            .icon(Icon::new(LucideIcon::X).size(px(16.)))
                            .ghost()
                            .xsmall()
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.close_pair_modal(window, cx);
                            })),
                    ),
            )
            .children(self.render_unfinished(busy, cx))
            .child(div().flex().gap(px(8.)).children(tabs))
            .when_some(retry, |form, lost| {
                let key = place_label(&lost.place);
                form.child(hint(format!("{} · {key}", tr::last_connection_unfinished())))
            })
            .when(method == Some(Method::Nearby), |form| {
                form.child(self.render_nearby_choice(busy, cx)).children(under(Field::Nearby))
            })
            .when(method == Some(Method::Number), |form| {
                form.child(
                    self.pairing_field(tr::short_number(), &self.pairing.number, cx)
                        .children(under(Field::Number)),
                )
            })
            .when(method == Some(Method::Address), |form| {
                form.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(4.))
                        .child(
                            div()
                                .flex()
                                .gap(px(10.))
                                .child(
                                    self.pairing_field(tr::address(), &self.pairing.address, cx)
                                        .flex_1(),
                                )
                                .child(
                                    self.pairing_field(tr::port(), &self.pairing.port, cx).w(px(96.)),
                                ),
                        )
                        .children(under(Field::Address)),
                )
            })
            .child(
                self.pairing_field(tr::one_code(), &form.code, cx)
                    .children(under(Field::Code))
                    .when(retry.is_none(), |field| field.child(hint(tr::code_from_host()))),
            )
            .when(old || outdated, |form| {
                let label = if outdated { tr::required_fingerprint() } else { tr::optional_fingerprint() };
                form.child(
                    self.pairing_field(label, &self.pairing.fingerprint, cx)
                        .children(under(Field::Fingerprint)),
                )
            })
            .children(problem.map(|(_, text)| alert(text)))
            .when_some(status, |form, result| {
                let (bg, fg, text) = match result {
                    Ok(text) => (tokens::SUCCESS_TAG_BG, tokens::SUCCESS_TAG_FG, text),
                    Err(text) => (0xFEF2F2, tokens::DANGER_FG, text),
                };
                form.child(
                    div()
                        .px(px(10.))
                        .py(px(8.))
                        .rounded(px(6.))
                        .bg(rgb(bg))
                        .text_color(rgb(fg))
                        .text_size(px(12.))
                        .child(text),
                )
            })
            .child(
                div()
                    .flex()
                    .justify_end()
                    .gap(px(8.))
                    .pt(px(4.))
                    .child(
                        Button::new("btn-cancel-pair")
                            .label(if busy { tr::cancel() } else { tr::close() })
                            .outline()
                            .small()
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.close_pair_modal(window, cx);
                            })),
                    )
                    .child(
                        Button::new("btn-submit-pair")
                            .label(match (busy, retry) {
                                (true, _) => tr::connecting(),
                                (_, Some(_)) => tr::retry_last_connection(),
                                _ => tr::connect(),
                            })
                            .primary()
                            .small()
                            .disabled(busy)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.submit_pairing(false, window, cx);
                            })),
                    ),
            )
            .when(method == Some(Method::Nearby), |form| {
                form.child(self.render_approval(busy, cx))
            });
        Some(modal(body).into_any_element())
    }

    pub(super) fn render_guest_question(&self, cx: &Context<Self>) -> Option<Div> {
        let panel = self.controller.read(cx).guest_question()?;
        Some(modal(visit_card::card(&panel, Self::VISIT, cx)))
    }
}

fn modal(content: impl IntoElement) -> Div {
    div()
        .absolute()
        .inset_0()
        .occlude()
        .bg(rgba(0x00000066))
        .flex()
        .items_center()
        .justify_center()
        .child(content)
}
