//! The real main window with its keyboard. Nothing leaves this process.
use std::{prelude::v1::test, sync::Arc};

use super::*;
use crate::{model::store::PairedHostRecord, transport::code::Granted};
use crate::platform::local_host::{LocalHostControl, tests::without_host};
use deskpane_iroh::{EndpointAddr, EndpointTicket, LanHost, SecretKey};
use gpui_kit::{TestAppContext, VisualTestContext};

type View = Entity<MainWindowView>;

const NUMBER: &str = "482 913 053";
const CODE: &str = "K7Q-2MX";

fn dialog(control: Arc<LocalHostControl>, run: impl FnOnce(View, &mut VisualTestContext)) {
    let mut app = TestAppContext::single();
    app.update(gpui_kit::init);
    let ctrl = app.update(|cx| cx.new(|cx| AppController::new(Some("test".into()), None, cx)));
    let local = app.new(|cx| LocalHostPanel::new(control, cx));
    let (view, cx) =
        app.add_window_view(|window, cx| MainWindowView::new(ctrl, local, window, cx));
    cx.update(|window, cx| view.update(cx, |view, cx| view.open_pair_modal(window, cx)));
    draw(cx);
    run(view, cx);
}

fn draw(cx: &mut VisualTestContext) {
    cx.run_until_parked();
    cx.update(|window, cx| window.draw(cx).clear(cx));
}

fn tab(view: &View, method: Method, cx: &mut VisualTestContext) {
    cx.update(|window, cx| {
        view.update(cx, |view, cx| view.pairing_method(method, window, cx));
    });
    draw(cx);
}

/// Replaces the text of a field, as typing or pasting does.
fn enter(view: &View, field: Field, text: &str, cx: &mut VisualTestContext) {
    cx.update(|window, cx| {
        view.update(cx, |view, cx| {
            let input = match field {
                Field::Number => &view.pairing.number,
                Field::Address => &view.pairing.address,
                _ => &view.pairing.code,
            };
            input.update(cx, |input, cx| input.set_value("", window, cx));
            view.focus_field(field, window, cx);
        })
    });
    draw(cx);
    if !text.is_empty() {
        cx.simulate_input(text);
    }
    draw(cx);
}

fn problem(view: &View, cx: &mut VisualTestContext) -> Option<Problem> {
    view.read_with(cx, |view, cx| view.pairing_problem(cx))
}

fn text(view: &View, field: Field, cx: &mut VisualTestContext) -> String {
    view.read_with(cx, |view, cx| {
        let form = &view.pairing;
        view.typed(if field == Field::Number { &form.number } else { &form.code }, cx)
    })
}

fn busy(view: &View, cx: &mut VisualTestContext) -> bool {
    view.read_with(cx, |view, cx| view.controller.read(cx).pairing_in_progress)
}

fn requests(view: &View, cx: &mut VisualTestContext) -> u64 {
    view.read_with(cx, |view, cx| view.controller.read(cx).pair_generation)
}

/// Whether this makes the form send exactly one request. A directory that is
/// off can have answered it already.
fn sends(
    view: &View,
    cx: &mut VisualTestContext,
    act: impl FnOnce(&mut VisualTestContext),
) -> bool {
    let before = requests(view, cx);
    act(cx);
    draw(cx);
    let sent = requests(view, cx) - before;
    assert!(sent < 2, "{sent}");
    sent == 1
}

fn stop(view: &View, cx: &mut VisualTestContext) {
    view.update(cx, |view, cx| {
        view.controller.update(cx, |ctrl, _| {
            ctrl.cancel_pairing();
            ctrl.pairing_status = None;
        });
        view.forget_problem(cx);
    });
}

fn at(field: Field, text: &str) -> Option<Problem> {
    Some((field, text.into()))
}

#[test]
fn the_code_stays_when_the_tab_changes_and_enter_submits() {
    without_host(|control| {
        dialog(control, |view, cx| {
            enter(&view, Field::Code, CODE, cx);
            for method in [Method::Number, Method::Address, Method::Nearby] {
                tab(&view, method, cx);
                assert_eq!(text(&view, Field::Code, cx), CODE);
            }
            // Nobody was chosen.
            enter(&view, Field::Code, CODE, cx);
            assert!(!sends(&view, cx, |cx| cx.simulate_keystrokes("enter")));
            assert_eq!(problem(&view, cx), at(Field::Nearby, tr::approval_choose()));

            tab(&view, Method::Number, cx);
            for (number, expected) in [
                ("482 913 054", tr::number_invalid()),
                ("", tr::number_invalid()),
                ("K7Q-2MX", tr::number_is_code()),
            ] {
                enter(&view, Field::Number, number, cx);
                assert!(!sends(&view, cx, |cx| cx.simulate_keystrokes("enter")));
                assert_eq!(problem(&view, cx), at(Field::Number, expected), "{number}");
            }
            // The message goes as soon as the field changes.
            enter(&view, Field::Number, NUMBER, cx);
            assert_eq!(problem(&view, cx), None);
            assert!(sends(&view, cx, |cx| cx.simulate_keystrokes("enter")));
            stop(&view, cx);

            for (code, expected) in [
                ("482 913", tr::code_for_old_clients()),
                ("K7Q-2M", tr::code_wrong()),
            ] {
                enter(&view, Field::Code, code, cx);
                assert!(!sends(&view, cx, |cx| cx.simulate_keystrokes("enter")));
                assert_eq!(problem(&view, cx), at(Field::Code, expected), "{code}");
            }
            // An empty code only moves on to its field.
            enter(&view, Field::Code, "", cx);
            enter(&view, Field::Number, NUMBER, cx);
            assert!(!sends(&view, cx, |cx| cx.simulate_keystrokes("enter")));
            cx.simulate_input(CODE);
            draw(cx);
            assert_eq!(text(&view, Field::Code, cx), CODE);

            cx.simulate_keystrokes("escape");
            view.read_with(cx, |view, _| assert!(!view.pairing.open));
            assert_eq!(text(&view, Field::Code, cx), "");
        });
    });
}

#[test]
fn pasting_number_and_code_fills_both_fields() {
    without_host(|control| {
        dialog(control, |view, cx| {
            for (field, pasted) in [
                (Field::Code, "482 913 053 K7Q-2MX"),
                (Field::Number, "https://deskpane.app/#id=482913053&key=K7Q2MX"),
            ] {
                enter(&view, Field::Number, "", cx);
                let sent = sends(&view, cx, |cx| enter(&view, field, pasted, cx));
                assert!(!sent, "nothing connects by itself");
                assert_eq!(text(&view, Field::Number, cx), NUMBER);
                assert_eq!(text(&view, Field::Code, cx), CODE);
                view.read_with(cx, |view, _| assert_eq!(view.pairing.method, Method::Number));
            }
        });
    });
}

#[test]
fn old_codes_and_approval_use_only_the_old_way() {
    without_host(|control| {
        dialog(control, |view, cx| {
            let form = |view: &View, approval, code: &str, cx: &mut VisualTestContext| {
                view.read_with(cx, |view, cx| view.pairing_form(approval, code, cx))
            };
            tab(&view, Method::Address, cx);
            enter(&view, Field::Address, "192.0.2.20", cx);
            assert!(matches!(
                form(&view, false, "482 913", cx),
                Ok(Submission::Old { port: 39450, code: Some(code), pin: None, .. }) if code == "482913"
            ));
            assert!(matches!(
                form(&view, false, CODE, cx),
                Ok(Submission::Code(Plan::New(Way::Address { port: 39450, .. })))
            ));

            let id = SecretKey::generate().public();
            let addr = EndpointAddr::new(id).with_ip_addr("192.0.2.20:39450".parse().unwrap());
            let ticket = EndpointTicket::new(addr).to_string();
            tab(&view, Method::Number, cx);
            let info = format!("123456 192.0.2.20:39450 {ticket} SHA256 {}", "ab".repeat(32));
            enter(&view, Field::Number, &info, cx);
            assert_eq!(text(&view, Field::Code, cx), "123456");
            let key = id.to_string();
            assert!(matches!(
                form(&view, false, "123456", cx),
                Ok(Submission::Old { port: 0, code: Some(_), pin: Some(pin), .. }) if pin == key
            ));
            enter(&view, Field::Number, &ticket, cx);
            let refused = form(&view, false, CODE, cx).err();
            assert_eq!(refused, at(Field::Code, tr::enter_six_digits()));

            tab(&view, Method::Nearby, cx);
            view.update(cx, |view, _| {
                let host = LanHost { name: "Office".into(), ticket, nearby: true };
                view.lan_hosts.insert(id, host);
                view.pairing.nearby = Some(id);
            });
            draw(cx);
            assert!(matches!(
                form(&view, true, "", cx),
                Ok(Submission::Old { port: 0, code: None, pin: Some(pin), .. }) if pin == key
            ));
            // Even six digits take the new way here, which never sends them.
            for code in [CODE, "482913"] {
                let result = form(&view, false, code, cx);
                assert!(matches!(result, Ok(Submission::Code(Plan::New(Way::Nearby(_))))));
            }
        });
    });
}

#[test]
fn an_unfinished_connection_can_be_repeated_with_its_code() {
    without_host(|control| {
        let id = SecretKey::generate().public();
        let addr = EndpointAddr::new(id).with_ip_addr("127.0.0.1:1".parse().unwrap());
        let address = format!("{}{}", deskpane_iroh::PREFIX, EndpointTicket::new(addr));
        let store = pending();
        store.add(crate::model::pending::Pending::new([7; 16], Place::Quic(address))).unwrap();
        dialog(control, |view, cx| {
            // The list is read without holding up the window.
            draw(cx);
            let lost = view.read_with(cx, |view, cx| {
                let [lost] = view.controller.read(cx).unfinished() else { panic!() };
                lost.clone()
            });
            cx.update(|window, cx| {
                view.update(cx, |view, cx| view.retry_pairing(lost, window, cx));
            });
            draw(cx);
            // It waits for the code, which nobody saved.
            assert!(!sends(&view, cx, |cx| cx.simulate_keystrokes("enter")));
            assert_eq!(problem(&view, cx), at(Field::Code, tr::retry_code_needed()));
            enter(&view, Field::Code, "482913", cx);
            assert!(!sends(&view, cx, |cx| cx.simulate_keystrokes("enter")));
            assert_eq!(problem(&view, cx), at(Field::Code, tr::retry_code_wrong()));
            enter(&view, Field::Code, CODE, cx);
            assert!(sends(&view, cx, |cx| cx.simulate_keystrokes("enter")));
            stop(&view, cx);
            // The normal form always begins a new attempt.
            tab(&view, Method::Address, cx);
            enter(&view, Field::Address, "192.0.2.20", cx);
            view.read_with(cx, |view, cx| {
                let result = view.pairing_form(false, CODE, cx);
                assert!(matches!(result, Ok(Submission::Code(Plan::New(_)))));
            });
        });
        assert_eq!(store.list().len(), 1);
    });
}

/// With Enter in the code field, or with the button "Connect".
fn submit(view: &View, button: bool, cx: &mut VisualTestContext) {
    cx.update(|window, cx| view.update(cx, |view, cx| view.focus_field(Field::Code, window, cx)));
    draw(cx);
    // "Close" stands between the field and the button.
    cx.simulate_keystrokes(if button { "tab tab enter" } else { "enter" });
    draw(cx);
}

#[test]
fn the_six_digits_that_are_shown_are_sent() {
    without_host(|control| {
        dialog(control, |view, cx| {
            tab(&view, Method::Number, cx);
            let pin = "ab".repeat(32);
            let info = format!("123456 127.0.0.1:1 SHA256 {pin}");
            enter(&view, Field::Number, &info, cx);
            assert_eq!(text(&view, Field::Code, cx), "123456");
            for button in [false, true] {
                for code in ["", "12345", "12345a", CODE] {
                    enter(&view, Field::Code, code, cx);
                    assert!(!sends(&view, cx, |cx| submit(&view, button, cx)));
                    let expected = at(Field::Code, tr::enter_six_digits());
                    assert_eq!(problem(&view, cx), expected, "{code} {button}");
                }
                enter(&view, Field::Code, "654 321", cx);
                view.read_with(cx, |view, cx| {
                    let code = view.typed(&view.pairing.code, cx);
                    assert!(matches!(
                        view.pairing_form(false, &code, cx),
                        Ok(Submission::Old { address, port: 1, code: Some(code), pin: Some(sent) })
                            if address == "127.0.0.1" && code == "654321" && sent == pin
                    ));
                });
                assert!(sends(&view, cx, |cx| submit(&view, button, cx)), "{button}");
                stop(&view, cx);
            }
        });
    });
}

#[test]
fn a_pasted_link_replaces_the_attempt_that_was_chosen_before() {
    without_host(|control| {
        dialog(control, |view, cx| {
            for button in [false, true] {
                let id = SecretKey::generate().public();
                let addr = EndpointAddr::new(id).with_ip_addr("127.0.0.1:1".parse().unwrap());
                let lost = Unconfirmed {
                    attempt: [7; 16],
                    purpose: deskpane_code::Purpose::LongTerm,
                    place: Place::Quic(format!("{}{}", deskpane_iroh::PREFIX, EndpointTicket::new(addr))),
                    key: None,
                };
                enter(&view, Field::Code, "", cx);
                cx.update(|window, cx| {
                    view.update(cx, |view, cx| view.retry_pairing(lost, window, cx));
                });
                draw(cx);
                cx.simulate_input("https://deskpane.app/#id=482913053&key=K7Q2MX");
                draw(cx);
                assert_eq!(text(&view, Field::Number, cx), NUMBER);
                view.read_with(cx, |view, cx| {
                    assert_eq!(view.pairing.method, Method::Number);
                    assert!(matches!(
                        view.pairing_form(false, CODE, cx),
                        Ok(Submission::Code(Plan::New(Way::Number(number))))
                            if number.digits() == "482913053"
                    ));
                });
                assert!(sends(&view, cx, |cx| submit(&view, button, cx)), "{button}");
                stop(&view, cx);
            }
        });
    });
}

fn form(view: &View, cx: &mut VisualTestContext) -> String {
    view.read_with(cx, |view, cx| view.form_text(cx).to_string())
}

/// The answer of a request that began long ago, or of an older one.
fn answer(view: &View, id: u64, result: Result<Granted, Failure>, cx: &mut VisualTestContext) {
    view.update(cx, |view, cx| {
        view.controller.update(cx, |ctrl, cx| ctrl.code_finished(id, result, None, cx));
    });
    draw(cx);
}

#[test]
fn the_form_is_locked_until_its_answer_arrives() {
    without_host(|control| {
        dialog(control, |view, cx| {
            // It takes the connection and never says anything.
            let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let port = silent.local_addr().unwrap().port();
            tab(&view, Method::Address, cx);
            enter(&view, Field::Address, "127.0.0.1", cx);
            cx.update(|window, cx| {
                view.update(cx, |view, cx| {
                    let port = port.to_string();
                    view.pairing.port.update(cx, |input, cx| input.set_value(port, window, cx));
                });
            });
            for button in [false, true] {
                enter(&view, Field::Code, CODE, cx);
                assert!(sends(&view, cx, |cx| submit(&view, button, cx)));
                assert!(busy(&view, cx));
                let shown = form(&view, cx);
                cx.write_to_clipboard(ClipboardItem::new_string(format!("{NUMBER} H4J-8PW")));
                let sent = sends(&view, cx, |cx| {
                    for field in [Field::Code, Field::Address] {
                        cx.update(|window, cx| {
                            view.update(cx, |view, cx| view.focus_field(field, window, cx));
                        });
                        draw(cx);
                        cx.simulate_input("9");
                        cx.simulate_keystrokes("backspace secondary-v enter");
                    }
                });
                assert!(!sent);
                assert_eq!(form(&view, cx), shown);
                view.read_with(cx, |view, _| assert_eq!(view.pairing.method, Method::Address));

                // Too old, then the right one.
                let id = requests(&view, cx);
                answer(&view, id - 1, Err(Failure::Busy), cx);
                assert!(busy(&view, cx) && problem(&view, cx).is_none());
                // A busy Host has not judged the code, which can be sent again.
                answer(&view, id, Err(Failure::Busy), cx);
                assert_eq!(problem(&view, cx), at(Field::General, tr::host_busy()));
                assert_eq!(form(&view, cx), shown);
                assert!(sends(&view, cx, |cx| submit(&view, button, cx)));
                answer(&view, requests(&view, cx), Err(Failure::WrongCode), cx);
                assert_eq!(problem(&view, cx), at(Field::Code, tr::code_wrong()));
                assert_eq!(form(&view, cx), shown);
                // It is open again, and an edit removes the message.
                cx.simulate_input("9");
                draw(cx);
                assert_ne!(form(&view, cx), shown);
                assert_eq!(problem(&view, cx), None);

                enter(&view, Field::Code, CODE, cx);
                assert!(sends(&view, cx, |cx| submit(&view, button, cx)));
                cx.simulate_keystrokes("escape");
                draw(cx);
                assert!(!busy(&view, cx), "the keyboard can always cancel");
                view.read_with(cx, |view, _| assert!(!view.pairing.open));
                cx.update(|window, cx| {
                    view.update(cx, |view, cx| view.open_pair_modal(window, cx));
                });
                tab(&view, Method::Address, cx);
            }

            // Success after a while opens the Host that was shown.
            enter(&view, Field::Code, CODE, cx);
            assert!(sends(&view, cx, |cx| submit(&view, false, cx)));
            let id = SecretKey::generate().public();
            let addr = EndpointAddr::new(id).with_ip_addr("127.0.0.1:1".parse().unwrap());
            let record = PairedHostRecord {
                host_id: deskpane_iroh::device_id(id),
                host_name: "Office".into(),
                address: format!("{}{}", deskpane_iroh::PREFIX, EndpointTicket::new(addr)),
                port: 0,
                cert_fingerprint: id.to_string(),
                auth_token: "token".into(),
                clipboard_enabled: false,
                selected_display_id: None,
                client_id: None,
            };
            let granted = Granted { attempt: [7; 16], record, visit: None };
            answer(&view, requests(&view, cx), Ok(granted), cx);
            let start = std::time::Instant::now();
            while busy(&view, cx) {
                assert!(start.elapsed().as_secs() < 20, "the pairing was never saved");
                draw(cx);
            }
            view.read_with(cx, |view, cx| {
                assert!(!view.pairing.open);
                let ctrl = view.controller.read(cx);
                assert_eq!(ctrl.selected_host_id, Some(deskpane_iroh::device_id(id)));
            });
        });
    });
}

#[test]
fn an_old_result_disappears_with_the_next_edit_or_error() {
    without_host(|control| {
        dialog(control, |view, cx| {
            let status = |view: &View, cx: &mut VisualTestContext| {
                view.read_with(cx, |view, cx| view.controller.read(cx).pairing_status.clone())
            };
            let show = |view: &View, cx: &mut VisualTestContext| {
                view.update(cx, |view, cx| {
                    view.controller.update(cx, |ctrl, _| ctrl.pairing_status = Some(Err("old".into())));
                });
            };
            tab(&view, Method::Address, cx);
            enter(&view, Field::Code, "482 913", cx);
            for input in ["address", "port", "fingerprint", "code"] {
                show(&view, cx);
                cx.update(|window, cx| {
                    view.update(cx, |view, cx| {
                        let input = match input {
                            "address" => &view.pairing.address,
                            "port" => &view.pairing.port,
                            "code" => &view.pairing.code,
                            _ => &view.pairing.fingerprint,
                        };
                        input.update(cx, |input, cx| input.focus(window, cx));
                    });
                });
                draw(cx);
                cx.simulate_input("1");
                draw(cx);
                assert_eq!(status(&view, cx), None, "{input}");
            }
            show(&view, cx);
            enter(&view, Field::Address, "", cx);
            show(&view, cx);
            assert!(!sends(&view, cx, |cx| submit(&view, true, cx)));
            assert_eq!(status(&view, cx), None);
            assert_eq!(problem(&view, cx), at(Field::Address, tr::invalid_address()));
        });
    });
}

#[test]
fn every_failure_is_shown_next_to_its_field() {
    use Field::*;
    let cases = [
        (Failure::NumberUnknown, Number, tr::number_unknown()),
        (Failure::DirectoryUnavailable, Number, tr::directory_silent()),
        (Failure::NoAnswer, General, tr::host_silent()),
        (Failure::AddressUnreachable, Address, tr::address_silent()),
        (Failure::NoEndpoint, Address, tr::host_without_endpoint()),
        (Failure::DirectRequired, Code, tr::visit_needs_udp()),
        (Failure::DirectUnclear, Code, tr::visit_needs_udp_unclear()),
        (Failure::WrongCode, Code, tr::code_wrong()),
        (Failure::WrongRetryCode, Code, tr::retry_code_wrong()),
        (Failure::CodeUsed, Code, tr::code_used()),
        (Failure::Busy, General, tr::host_busy()),
        (Failure::RetryUnknown, General, tr::retry_unknown()),
        (Failure::Full, General, tr::host_full()),
        (Failure::NotCompleted, General, tr::pairing_not_completed()),
        (Failure::OldCode, Code, tr::code_for_old_clients()),
    ];
    for (failure, field, text) in cases {
        assert_eq!(explain(&failure, Some(Method::Number), false), (field, text.into()));
    }
    let used = explain(&Failure::CodeUsed, Some(Method::Number), true);
    assert_eq!(used, (Code, tr::code_used_retry().into()));
    let silent = explain(&Failure::UdpSilent(41000), Some(Method::Address), false);
    assert_eq!(silent, (Address, tr::udp_silent(41000)));
    assert!(silent.1.contains("41000") && !silent.1.contains("39450"));
    // What to do next depends on how the Host was found.
    for (method, refused, old) in [
        (
            Some(Method::Nearby),
            (General, tr::not_admitted_nearby()),
            (Code, tr::host_outdated_nearby()),
        ),
        (Some(Method::Number), (Number, tr::not_admitted_number()), (Number, tr::host_outdated())),
        (
            Some(Method::Address),
            (Address, tr::not_admitted_address()),
            (Code, tr::host_outdated_address()),
        ),
        (None, (General, tr::not_admitted_retry()), (General, tr::host_outdated())),
    ] {
        let shown = |failure| explain(&failure, method, false);
        assert_eq!(shown(Failure::NotAdmitted), (refused.0, refused.1.into()));
        assert_eq!(shown(Failure::OldHost), (old.0, old.1.into()));
    }
}

#[test]
fn an_address_that_seems_older_needs_its_fingerprint() {
    without_host(|control| {
        dialog(control, |view, cx| {
            // It never answers, so only this test does. The usual port could
            // belong to a real Host.
            let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let port = silent.local_addr().unwrap().port();
            tab(&view, Method::Address, cx);
            enter(&view, Field::Address, "127.0.0.1", cx);
            cx.update(|window, cx| {
                view.update(cx, |view, cx| {
                    let port = port.to_string();
                    view.pairing.port.update(cx, |input, cx| input.set_value(port, window, cx));
                });
            });
            enter(&view, Field::Code, CODE, cx);
            assert!(sends(&view, cx, |cx| submit(&view, false, cx)));
            answer(&view, requests(&view, cx), Err(Failure::OldHost), cx);
            assert_eq!(problem(&view, cx), at(Field::Code, tr::host_outdated_address()));

            // Whoever answered there may only want the six digits.
            enter(&view, Field::Code, "482 913", cx);
            let pin = |view: &View, text: &str, cx: &mut VisualTestContext| {
                cx.update(|window, cx| {
                    view.update(cx, |view, cx| {
                        let input = view.pairing.fingerprint.clone();
                        input.update(cx, |input, cx| input.set_value(text.to_owned(), window, cx));
                    });
                });
                draw(cx);
            };
            for short in ["", "abcd"] {
                pin(&view, short, cx);
                assert!(!sends(&view, cx, |cx| submit(&view, false, cx)));
                assert_eq!(problem(&view, cx), at(Field::Fingerprint, tr::fingerprint_needed()));
            }
            let whole = "AB:".repeat(32);
            pin(&view, &whole, cx);
            view.read_with(cx, |view, cx| {
                let form = view.pairing_form(false, "482913", cx);
                assert!(matches!(form, Ok(Submission::Old { pin: Some(pin), .. }) if pin == whole));
            });
            // Another address was not judged, and approval never needs digits.
            pin(&view, "", cx);
            enter(&view, Field::Address, "127.0.0.2", cx);
            view.read_with(cx, |view, cx| {
                let form = view.pairing_form(false, "482913", cx);
                assert!(matches!(form, Ok(Submission::Old { pin: None, .. })));
            });
        });
    });
}

fn pending() -> crate::model::pending::PendingStore {
    let path = crate::platform::profile_dir().join("client_pending.json");
    crate::model::pending::PendingStore::new(path)
}

/// The record of a pairing that the Host has accepted.
fn office() -> PairedHostRecord {
    let id = SecretKey::generate().public();
    let addr = EndpointAddr::new(id).with_ip_addr("127.0.0.1:1".parse().unwrap());
    PairedHostRecord {
        host_id: deskpane_iroh::device_id(id),
        host_name: "Office".into(),
        address: format!("{}{}", deskpane_iroh::PREFIX, EndpointTicket::new(addr)),
        port: 0,
        cert_fingerprint: id.to_string(),
        auth_token: "token".into(),
        clipboard_enabled: false,
        selected_display_id: None,
        client_id: None,
    }
}

/// With a tray icon or a desktop window, closing the main window only hides it.
#[test]
fn hiding_the_window_cancels_like_closing_it() {
    use crate::{
        model::pending::Pending,
        transport::client::{HostClientEvent, PairOutcome},
    };

    without_host(|control| {
        dialog(control, |view, cx| {
            let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let port = silent.local_addr().unwrap().port();
            let ctrl = view.read_with(cx, |view, _| view.controller.clone());
            #[cfg(windows)]
            cx.update(|window, cx| {
                let panel = view.read(cx).local_host.clone();
                let session = window.window_handle();
                ctrl.update(cx, |ctrl, _| ctrl.session_window = Some(session));
                crate::platform::tray::bind_main_window(window, cx, panel, ctrl.clone(), None);
            });
            enter(&view, Field::Code, CODE, cx);
            for approval in [true, false] {
                let record = office();
                let lost = Pending::new([9; 16], Place::Quic(record.address.clone()));
                let request = ctrl.update(cx, |ctrl, _| {
                    // The Host has the code already, and its result is on the way.
                    pending().add(lost.clone()).unwrap();
                    ctrl.start_pairing("127.0.0.1".into(), port, None, None);
                    ctrl.pairing_status = Some(Ok("waiting".into()));
                    ctrl.pair_generation
                });
                #[cfg(windows)]
                assert!(!cx.simulate_close(), "hidden only");
                #[cfg(not(windows))]
                ctrl.update(cx, |ctrl, cx| ctrl.main_window_hidden(cx));
                draw(cx);
                assert!(view.read_with(cx, |view, _| !view.pairing.open));
                assert_eq!(text(&view, Field::Code, cx), "");
                ctrl.update(cx, |ctrl, cx| {
                    assert!(!ctrl.pairing_in_progress && ctrl.pairing_status.is_none());
                    let event = if approval {
                        let outcome = PairOutcome {
                            approved: true,
                            reason: None,
                            host_id: record.host_id.clone(),
                            host_name: record.host_name.clone(),
                            auth_token: Some(record.auth_token.clone()),
                            cert_fingerprint: record.cert_fingerprint.clone(),
                        };
                        HostClientEvent::PairFinished(request, Ok(outcome))
                    } else {
                        let granted = Granted { attempt: lost.attempt, record, visit: None };
                        HostClientEvent::CodeFinished(request, Ok(granted), None)
                    };
                    ctrl.handle_host_event(event, cx);
                    assert!(ctrl.store_data.hosts.is_empty());
                    assert_eq!(*ctrl.host_link(), HostLink::Disconnected);
                    assert!(ctrl.pairings.store().load().hosts.is_empty());
                });
                // What the Host has accepted can still be finished.
                cx.update(|window, cx| {
                    view.update(cx, |view, cx| view.open_pair_modal(window, cx));
                });
                draw(cx);
                ctrl.update(cx, |ctrl, _| {
                    assert_eq!(ctrl.unfinished()[0].attempt, lost.attempt);
                    pending().remove(&lost.attempt).unwrap();
                });
            }
            ctrl.update(cx, |ctrl, _| ctrl.session_window = None);
        });
    });
}

#[test]
fn an_open_dialog_drops_an_attempt_that_the_host_has_forgotten() {
    without_host(|control| {
        dialog(control, |view, cx| {
            let ctrl = view.read_with(cx, |view, _| view.controller.clone());
            let lost = crate::model::pending::Pending::new([9; 16], Place::Quic(office().address));
            ctrl.update(cx, |ctrl, cx| {
                pending().add(lost).unwrap();
                ctrl.refresh_unfinished(cx);
            });
            // It is read in the background.
            let start = std::time::Instant::now();
            while ctrl.read_with(cx, |ctrl, _| ctrl.unfinished().is_empty()) {
                assert!(start.elapsed().as_secs() < 20, "the attempt was never read");
                cx.run_until_parked();
                std::thread::yield_now();
            }
            draw(cx);
            cx.update(|window, cx| {
                view.update(cx, |view, cx| {
                    let lost = view.controller.read(cx).unfinished()[0].clone();
                    view.retry_pairing(lost, window, cx);
                    assert!(view.pairing.retry.is_some());
                });
            });
            // Nothing changes until the Host has forgotten it.
            let second = std::time::Duration::from_secs(1);
            for (age, over) in [(15 * 60 - 60, false), (15 * 60, true)] {
                ctrl.update(cx, |ctrl, _| ctrl.age_unfinished(second * age));
                cx.executor().advance_clock(second);
                draw(cx);
                assert_eq!(view.read_with(cx, |view, _| view.pairing.retry.is_none()), over);
            }
            view.read_with(cx, |view, cx| {
                assert!(view.pairing.retry.is_none());
                assert!(view.controller.read(cx).unfinished().is_empty());
            });
            assert_eq!(problem(&view, cx), at(Field::General, tr::retry_unknown()));
        });
    });
}

#[test]
fn asking_again_does_not_give_an_attempt_more_time() {
    without_host(|control| {
        dialog(control, |view, cx| {
            let ctrl = view.read_with(cx, |view, _| view.controller.clone());
            let minutes = |minutes: u64| std::time::Duration::from_secs(60 * minutes);
            for button in [false, true] {
                let lost = Unconfirmed {
                    attempt: [button as u8; 16],
                    purpose: deskpane_code::Purpose::Temporary,
                    place: crate::model::pending::Place::Quic(office().address),
                    key: Some(SecretKey::generate()),
                };
                let no_answer = || Err(Failure::Unfinished(Box::new(lost.clone())));
                ctrl.update(cx, |ctrl, cx| {
                    ctrl.age_unfinished(minutes(0));
                    ctrl.pairing_in_progress = true;
                    ctrl.code_finished(ctrl.pair_generation, no_answer(), None, cx);
                });
                enter(&view, Field::Code, CODE, cx);
                // The answer gets lost again shortly before the end.
                ctrl.update(cx, |ctrl, _| ctrl.age_unfinished(minutes(14)));
                let repeat = |cx: &mut VisualTestContext| {
                    cx.update(|window, cx| {
                        view.update(cx, |view, cx| view.retry_pairing(lost.clone(), window, cx));
                    });
                };
                assert!(sends(&view, cx, repeat), "{button}");
                let id = requests(&view, cx);
                answer(&view, id, no_answer(), cx);
                assert!(!busy(&view, cx) && view.read_with(cx, |view, _| view.pairing.retry.is_some()));
                // The list has not been looked at since then.
                ctrl.update(cx, |ctrl, _| ctrl.age_unfinished(minutes(15)));
                assert!(!sends(&view, cx, |cx| submit(&view, button, cx)), "{button}");
                assert!(!busy(&view, cx));
                assert_eq!(problem(&view, cx), at(Field::General, tr::retry_unknown()));
                // Neither does an entry that was still on the screen.
                assert!(!sends(&view, cx, repeat), "{button}");
                assert_eq!(problem(&view, cx), at(Field::General, tr::retry_unknown()));
            }
        });
    });
}

#[test]
fn an_attempt_that_the_host_refused_for_good_is_not_offered_again() {
    without_host(|control| {
        dialog(control, |view, cx| {
            let ctrl = view.read_with(cx, |view, _| view.controller.clone());
            let lost = |attempt| Unconfirmed {
                attempt: [attempt; 16],
                purpose: deskpane_code::Purpose::Temporary,
                place: Place::Quic(office().address),
                key: Some(SecretKey::generate()),
            };
            for (attempt, refusal, over) in [
                (1, Failure::NotCompleted, true),
                (2, Failure::CodeUsed, true),
                (3, Failure::RetryUnknown, true),
                (4, Failure::Busy, false),
            ] {
                let lost = lost(attempt);
                ctrl.update(cx, |ctrl, cx| {
                    ctrl.pairing_in_progress = true;
                    let failure = Failure::Unfinished(Box::new(lost.clone()));
                    ctrl.code_finished(ctrl.pair_generation, Err(failure), None, cx);
                    assert_eq!(ctrl.unfinished().len(), 1);
                });
                enter(&view, Field::Code, CODE, cx);
                assert!(sends(&view, cx, |cx| {
                    cx.update(|window, cx| {
                        view.update(cx, |view, cx| view.retry_pairing(lost.clone(), window, cx));
                    });
                }));
                let (id, wanted) = (requests(&view, cx), explain(&refusal, None, false));
                answer(&view, id, Err(refusal), cx);
                assert_eq!(problem(&view, cx), Some(wanted), "{attempt}");
                ctrl.read_with(cx, |ctrl, _| assert_eq!(ctrl.unfinished().is_empty(), over, "{attempt}"));
            }
        });
    });
}

#[test]
fn closing_the_window_cancels_like_closing_the_dialog() {
    without_host(|control| {
        dialog(control, |view, cx| {
            // It takes the connection and never says anything.
            let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let address = "127.0.0.1".to_owned();
            let port = silent.local_addr().unwrap().port();
            let ctrl = view.read_with(cx, |view, _| view.controller.clone());
            drop(view);
            let request = ctrl.update(cx, |ctrl, _| {
                ctrl.start_pairing(address, port, None, None);
                ctrl.pair_generation
            });
            cx.update(|window, cx| {
                let handle = window.window_handle();
                ctrl.update(cx, |ctrl, _| ctrl.main_window = Some(handle));
                window.remove_window();
            });
            cx.run_until_parked();
            ctrl.update(cx, |ctrl, cx| {
                assert!(ctrl.main_window.is_none(), "the window has gone");
                assert!(!ctrl.pairing_in_progress);
                // The approval arrives afterwards.
                let granted = Granted { attempt: [7; 16], record: office(), visit: None };
                ctrl.code_finished(request, Ok(granted), None, cx);
                assert!(ctrl.store_data.hosts.is_empty() && !ctrl.is_session_open());
            });
        });
    });
}
