use super::*;
use Purpose::*;
fn t(n: u64) -> Time {
    Time {
        mono_ms: n,
        unix_ms: n,
    }
}
fn start(n: u8) -> Start {
    Start {
        peer: [n; 32],
        attempt: [n; 16],
        retry: false,
        outside: false,
        entry: Entry::Lan,
    }
}
fn retry(n: u8, peer: u8) -> Start {
    Start {
        peer: [peer; 32],
        retry: true,
        outside: true,
        ..start(n)
    }
}
fn proof(n: u8) -> Option<Proof> {
    Some(Proof {
        identity: [n; 32],
        name: "guest".into(),
        desktop_capable: true,
        admission: None,
    })
}
fn grant(r: Result<Outcome, Error>) -> Token {
    let Outcome::Granted { token, .. } = r.unwrap() else {
        panic!()
    };
    token
}
fn guest(h: &mut Host, n: u8) -> Token {
    h.create(t(0), Temporary, true).unwrap();
    let x = h.begin(t(0), start(n), None).unwrap();
    grant(h.resolve(t(0), x, proof(n), false))
}
fn pair(h: &mut Host, n: u8, now: u64) -> Id {
    let id = h.create(t(0), LongTerm, false).unwrap().0;
    let x = h.begin(t(now), start(n), None).unwrap();
    assert!(matches!(
        h.resolve(t(now), x, proof(9), true),
        Ok(Outcome::Save { .. })
    ));
    id
}
fn live(r: Open) -> Id {
    let Open::Live(id) = r else { panic!("{r:?}") };
    id
}
fn wrong(h: &mut Host, s: Start, number: Option<Number>) {
    let x = h.begin(t(0), s, number).unwrap();
    assert!(x.credential().is_some());
    assert!(h.finish(t(0), x, None, true).is_err())
}
#[test]
fn entry_and_budgets() {
    let mut h = Host::default();
    let n = Number::canonical("482913053").unwrap();
    let outside = || Start {
        outside: true,
        entry: Entry::Number(n),
        ..start(1)
    };
    h.create(t(0), Temporary, true).unwrap();
    assert!(h.begin(t(0), outside(), None).is_err());
    assert!(h
        .begin(
            t(0),
            Start {
                outside: true,
                ..start(1)
            },
            Some(n)
        )
        .is_err());
    let p = h.issue_pass(t(0)).unwrap();
    let manual = || Start {
        entry: Entry::Pass(p),
        ..outside()
    };
    wrong(&mut h, manual(), None);
    assert!(h.begin(t(0), manual(), None).is_err());
    for _ in 0..4 {
        wrong(&mut h, outside(), Some(n))
    }
    let x = h.begin(t(0), outside(), Some(n)).unwrap();
    assert!(x.credential().is_none());
    assert!(h.finish(t(0), x, None, true).is_err());
    assert_eq!(h.attempts(), Some((5, 5)));
    for _ in 0..4 {
        wrong(&mut h, start(2), None)
    }
    let x = h.begin(t(0), start(3), None).unwrap();
    assert!(matches!(
        h.resolve(t(0), x, proof(3), true),
        Ok(Outcome::Granted { .. })
    ));
    h.create(t(0), Temporary, false).unwrap();
    for _ in 0..10 {
        wrong(&mut h, start(2), None)
    }
    assert_eq!(h.attempts(), None);
    let p = h.issue_pass(t(0)).unwrap();
    assert!(h
        .begin(
            t(MINUTE),
            Start {
                entry: Entry::Pass(p),
                ..outside()
            },
            None
        )
        .is_err());
}
#[test]
fn concurrency_and_rolling_minute() {
    let mut h = Host::default();
    let n = Number::canonical("482913053").unwrap();
    let mut all = vec![];
    for outside in [false, true] {
        let s = || Start {
            outside,
            entry: Entry::Number(n),
            ..start(1)
        };
        for _ in 0..3 {
            all.push(h.begin(t(0), s(), Some(n)).unwrap())
        }
        assert!(matches!(h.begin(t(0), s(), Some(n)), Err(Error::Busy)));
    }
    for x in all {
        assert!(h.finish(t(0), x, None, true).is_err())
    }
    for _ in 3..20 {
        let x = h.begin(t(0), start(1), None).unwrap();
        assert!(h.finish(t(0), x, None, true).is_err())
    }
    assert!(matches!(
        h.begin(t(MINUTE - 1), start(1), None),
        Err(Error::Busy)
    ));
    assert!(h.begin(t(MINUTE), start(1), None).is_ok());
}
#[test]
fn concurrent_winner_and_save_failure() {
    for success in [false, true] {
        let mut h = Host::default();
        let id = pair(&mut h, 1, 0);
        assert!(matches!(
            h.begin(t(0), retry(1, 9), None),
            Err(Error::WaitForSave)
        ));
        let pass = h.issue_pass(t(0)).unwrap();
        let x = h
            .begin(
                t(0),
                Start {
                    outside: true,
                    entry: Entry::Pass(pass),
                    ..start(2)
                },
                None,
            )
            .unwrap();
        let Ok(Outcome::Wait(v)) = h.resolve(t(0), x, proof(2), true) else {
            panic!()
        };
        assert_eq!(
            h.saved(t(1), id, success.then(Token::default)).is_ok(),
            success
        );
        let r = h.admit(t(1), v, true);
        if success {
            assert!(matches!(r, Err(Error::Used)))
        } else {
            assert!(matches!(r, Ok(Outcome::Save { .. })))
        }
    }
}
#[test]
fn void_during_save() {
    for success in [false, true] {
        for cause in 0..6 {
            let mut h = Host::default();
            let g = guest(&mut h, 8);
            let id = pair(&mut h, 1, 0);
            match cause {
                0 => h.revoke(id),
                1 => {
                    h.set_access(false);
                    h.set_access(true)
                }
                2 => {
                    h.create(t(0), Temporary, false).unwrap();
                }
                3 => h.tick(t(LIFE)),
                4 => {
                    live(h.open_guest(t(0), [8; 32], &g.0, false));
                }
                _ => {
                    for _ in 0..10 {
                        wrong(&mut h, start(3), None)
                    }
                }
            }
            let r = h.saved(
                t(if cause == 3 { LIFE } else { 0 }),
                id,
                success.then(Token::default),
            );
            if success && cause < 2 {
                assert!(matches!(r, Ok(Outcome::Withdraw(_))))
            } else {
                assert_eq!(r.is_ok(), success)
            }
            assert_eq!(h.paired.contains(&[9; 32]), success && cause >= 2);
            assert!(h.current.as_ref().is_none_or(|c| c.record.id != id));
        }
    }
}
#[test]
fn retry_binds_both_keys_and_attempt_until_superseded() {
    let mut h = Host::default();
    let id = pair(&mut h, 1, 0);
    let _token = grant(h.saved(t(0), id, Some(Token::default())));
    let next = pair(&mut h, 2, 0);
    assert!(h.saved(t(0), next, None).is_err());
    for (n, k) in [(2, 9), (1, 3)] {
        assert!(matches!(
            h.begin(t(0), retry(n, k), None),
            Err(Error::RetryUnknown)
        ))
    }
    for k in [9, 1] {
        let x = h.begin(t(0), retry(1, k), None).unwrap();
        let _token = grant(h.resolve(t(0), x, proof(9), true));
    }
    let x = h.begin(t(0), retry(1, 9), None).unwrap();
    let next = pair(&mut h, 3, 0);
    let _token = grant(h.saved(t(0), next, Some(Token::default())));
    assert!(matches!(
        h.resolve(t(0), x, proof(9), true),
        Err(Error::RetryUnknown)
    ));
    assert!(matches!(
        h.begin(t(0), retry(1, 1), None),
        Err(Error::RetryUnknown)
    ));
    h.pairing_changed([9; 32], true);
    assert!(h.kept.is_empty());
}
#[test]
fn separate_retry_budget_and_deadlines() {
    let mut h = Host::default();
    let _g = guest(&mut h, 1);
    h.create(t(0), LongTerm, false).unwrap();
    for _ in 0..5 {
        wrong(&mut h, retry(1, 1), None)
    }
    assert!(matches!(
        h.begin(t(0), retry(1, 1), None),
        Err(Error::RetryUnknown)
    ));
    assert_eq!(h.attempts(), Some((0, 0)));
    for at in [0, LIFE - 1] {
        let mut h = Host::default();
        let id = pair(&mut h, 1, at);
        let _token = grant(h.saved(t(at), id, Some(Token::default())));
        let end = LIFE.max(at + GAP);
        h.tick(t(end - 1));
        assert_eq!(h.kept.len(), 1);
        h.tick(t(end));
        assert!(h.kept.is_empty());
    }
}
#[test]
fn no_role_change_or_charge_on_valid_refusal() {
    let mut h = Host::default();
    for n in 1..=4 {
        let _token = guest(&mut h, n);
    }
    h.create(t(0), Temporary, false).unwrap();
    assert!(h.begin(t(0), start(1), None).is_err());
    for (identity, capable, reason) in [
        (6, true, Error::Refused),
        (5, false, Error::DirectRequired),
        (5, true, Error::Full),
    ] {
        let x = h.begin(t(0), start(5), None).unwrap();
        let mut p = proof(identity).unwrap();
        p.desktop_capable = capable;
        assert_eq!(h.resolve(t(0), x, Some(p), true).err(), Some(reason))
    }
    h.create(t(0), LongTerm, false).unwrap();
    for (identity, reason) in [(1, Error::Refused), (5, Error::Full)] {
        let x = h.begin(t(0), start(5), None).unwrap();
        assert_eq!(
            h.resolve(t(0), x, proof(identity), false).err(),
            Some(reason)
        )
    }
    assert_eq!(h.attempts(), Some((0, 0)));
}
#[test]
fn real_exchange_lost_result_after_replacement() {
    use deskpane_code::{Client, Connection, Request};
    use deskpane_protocol::code::{Bytes, Kind};
    use iroh_base::SecretKey;
    let mut h = Host::default();
    let device = SecretKey::from_bytes(&[4; 32]);
    let (id, code) = h.create(t(0), LongTerm, false).unwrap();
    let text = code.grouped();
    let mut attempt = [0; 16];
    for retry in [false, true] {
        let peer = if retry {
            device.public()
        } else {
            SecretKey::from_bytes(&[2; 32]).public()
        };
        let conn = || {
            Connection::new(
                SecretKey::from_bytes(&[1; 32]).public(),
                peer,
                Bytes([3 + u8::from(retry); 32]),
            )
        };
        let code = Code::parse(&text).unwrap();
        let (client, msg) = if retry {
            Client::retry(conn(), code, LongTerm, attempt)
        } else {
            Client::start(conn(), code, None)
        }
        .unwrap();
        let r = Request::parse(conn(), msg).unwrap();
        attempt = r.attempt();
        let x = h
            .begin(
                t(0),
                Start::from_request(&r, *peer.as_bytes(), retry).unwrap(),
                None,
            )
            .unwrap();
        let (server, msg) = if retry {
            r.answer_retry(x.retry_credential()).ok().unwrap()
        } else {
            r.answer(x.credential()).unwrap()
        };
        let msg = client
            .check(msg)
            .unwrap()
            .finish("App".into(), Kind::App, (!retry).then_some(&device))
            .unwrap();
        let a = server.verify(msg).unwrap();
        let result = h.finish(t(0), x, Some(a), true);
        if retry {
            assert!(*grant(result).0 == [7; 32]);
            assert_eq!(h.attempts(), Some((0, 0)));
        } else {
            assert!(matches!(result, Ok(Outcome::Save { .. })));
            let _token = grant(h.saved(t(0), id, Some(Token(Zeroizing::new([7; 32])))));
            h.create(t(0), Temporary, true).unwrap();
        }
    }
}
#[test]
fn sleep_jump_and_each_gap() {
    for now in [
        Time {
            mono_ms: LIFE,
            unix_ms: 0,
        },
        Time {
            mono_ms: 0,
            unix_ms: LIFE,
        },
    ] {
        let mut h = Host::default();
        h.create(t(0), Temporary, false).unwrap();
        h.tick(t(LIFE - 1));
        assert!(h.current.is_some());
        h.tick(now);
        assert!(h.current.is_none());
    }
    let mut h = Host::default();
    let g = guest(&mut h, 1);
    assert_eq!(h.open_guest(t(0), [1; 32], &[0; 32], false), Open::Denied);
    for n in 0..5 {
        let id = live(h.open_guest(t(n * LIFE + GAP), [1; 32], &g.0, false));
        h.tick(Time {
            mono_ms: n * LIFE + GAP,
            unix_ms: 100 * LIFE,
        });
        assert!(h.accepts_input(id));
        h.closed(t((n + 1) * LIFE), id);
    }
    live(h.open_guest(t(5 * LIFE + GAP), [1; 32], &g.0, false));
    h.resumed(
        t(6 * LIFE),
        Time {
            mono_ms: 6 * LIFE,
            unix_ms: 7 * LIFE,
        },
    );
    assert!(h.guests.is_empty() && h.kept.is_empty());
}
#[test]
fn takeover_races_and_stale_cleanup() {
    for race in 0..5 {
        let mut h = Host::default();
        let g = guest(&mut h, 1);
        let a = [2; 32];
        let b = [3; 32];
        let key = [1; 32];
        h.pairing_changed(a, true);
        h.pairing_changed(b, true);
        h.create(t(0), LongTerm, false).unwrap();
        let first = live(h.open_guest(t(0), key, &g.0, false));
        assert!(h.current.is_none());
        assert!(h.create(t(0), LongTerm, false).is_err());
        h.create(t(0), Temporary, false).unwrap();
        assert_eq!(h.open_paired(t(0), a, true, true), Open::GuestBusy);
        let Open::StopGuest { old, reservation } = h.open_paired(t(0), a, false, true) else {
            panic!()
        };
        assert_eq!(old, first);
        assert!(!h.accepts_input(old) && !h.accepts_input(reservation));
        assert_eq!(h.open_guest(t(1), key, &g.0, false), Open::Busy);
        assert_eq!(h.open_paired(t(1), b, false, true), Open::Busy);
        match race {
            1 => {
                h.closed(t(2), reservation);
            }
            2 => h.pairing_changed(a, false),
            3 => h.set_access(false),
            4 => assert!(!h.reservation_live(t(5001), reservation)),
            _ => assert!(h.reservation_live(t(5000), reservation)),
        }
        let at = if race == 4 { 5001 } else { 5000 };
        assert_eq!(h.closed(t(at), old), (race == 0).then_some(reservation));
        if race == 3 {
            assert!(h.guests.is_empty());
            continue;
        }
        if race == 0 {
            h.closed(t(at), old);
            assert!(h.accepts_input(reservation));
            for i in 0..6 {
                assert_eq!(h.open_guest(t(at + i * 1000), key, &g.0, false), Open::Busy);
                assert_eq!(h.open_paired(t(at + i * 1000), b, false, true), Open::Busy);
            }
            h.closed(t(at + 6000), reservation);
        }
        assert_eq!(h.open_guest(t(at + GAP), key, &g.0, true), Open::TakenOver);
        live(h.open_guest(t(at + GAP), key, &g.0, false));
        assert_eq!(
            h.open_paired(t(at + GAP), a, true, false),
            if race == 2 {
                Open::Denied
            } else {
                Open::GuestBusy
            }
        );
    }
}
#[test]
fn click_targets_current_role_and_busy_never_extends() {
    let mut h = Host::default();
    let g = guest(&mut h, 1);
    let other = guest(&mut h, 2);
    let a = [3; 32];
    h.pairing_changed(a, true);
    let id = live(h.open_guest(t(0), [1; 32], &g.0, false));
    h.closed(t(0), id);
    let new = live(h.open_guest(t(0), [2; 32], &other.0, false));
    assert!(matches!(h.open_paired(t(0),a,false,true),Open::StopGuest{old,..} if old==new));
    let active = h.closed(t(0), new).unwrap();
    assert_eq!(h.open_guest(t(GAP), [1; 32], &g.0, false), Open::Busy);
    assert_eq!(h.open_guest(t(GAP + 1), [1; 32], &g.0, false), Open::Denied);
    h.closed(t(GAP + 1), active);
    live(h.open_paired(t(GAP + 1), a, false, true));
}
#[test]
fn revocation_and_access_interrupt_in_flight_results() {
    let mut h = Host::default();
    let g = guest(&mut h, 1);
    let code = h.current.as_ref().unwrap().record.id;
    let live_id = live(h.open_guest(t(0), [1; 32], &g.0, false));
    h.revoke(code);
    assert!(!h.accepts_input(live_id));
    assert_eq!(h.open_guest(t(0), [1; 32], &g.0, false), Open::Denied);
    assert!(matches!(
        h.begin(t(0), retry(1, 1), None),
        Err(Error::RetryUnknown)
    ));
    let id = pair(&mut h, 2, 0);
    let _token = grant(h.saved(t(0), id, Some(Token::default())));
    let x = h.begin(t(0), retry(2, 9), None).unwrap();
    h.set_access(false);
    assert_eq!(h.open_paired(t(0), [9; 32], false, false), Open::Denied);
    h.set_access(true);
    assert!(matches!(
        h.resolve(t(0), x, proof(9), true),
        Err(Error::Refused)
    ));
    live(h.open_paired(t(0), [9; 32], false, false));
    h.pairing_changed([9; 32], false);
    assert!(h.kept.is_empty());
}
#[test]
fn replacement_during_verification_and_restart() {
    let mut h = Host::default();
    let id = h.create(t(0), LongTerm, false).unwrap().0;
    let x = h.begin(t(0), start(1), None).unwrap();
    h.create(t(0), Temporary, true).unwrap();
    h.revoke(id);
    assert!(matches!(
        h.resolve(t(0), x, proof(9), true),
        Err(Error::Refused)
    ));
    assert_eq!(h.attempts(), Some((0, 0)));
    let x = h.begin(t(0), start(2), None).unwrap();
    let g = grant(h.resolve(t(0), x, proof(2), true));
    assert!(h.guest([2; 32]).unwrap().audio);
    let mut restarted = Host::default();
    assert_eq!(
        restarted.open_guest(t(1), [2; 32], &g.0, false),
        Open::Denied
    );
    assert!(matches!(
        restarted.begin(t(1), retry(2, 2), None),
        Err(Error::RetryUnknown)
    ));
}
