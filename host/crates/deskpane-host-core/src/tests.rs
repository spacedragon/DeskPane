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
        tag: None,
        peer: [n; 32],
        tls: false,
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
    guest_at(h, n, t(0))
}
fn guest_at(h: &mut Host, n: u8, admitted: Time) -> Token {
    h.create(admitted, Temporary, true).unwrap();
    let x = h.begin(admitted, start(n), None).unwrap();
    grant(h.resolve(admitted, x, proof(n), false))
}
fn pair(h: &mut Host, n: u8, now: u64) -> SaveGuard {
    h.create(t(0), LongTerm, false).unwrap();
    let x = h.begin(t(now), start(n), None).unwrap();
    let Ok(Outcome::Save { guard, .. }) = h.resolve(t(now), x, proof(9), true) else {
        panic!()
    };
    guard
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
            let guard = pair(&mut h, 1, 0);
            let id = h.current.as_ref().unwrap().record.id;
            match cause {
                0 => assert_eq!(h.revoke(id), (Revocation::Pending, None)),
                1 => {
                    h.set_access(false);
                    h.set_access(true);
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
                guard,
                success.then(Token::default),
            );
            if success && cause < 2 {
                assert!(matches!(r, Ok(Outcome::Withdraw { .. })))
            } else {
                assert_eq!(r.is_ok(), success)
            }
            assert_eq!(h.paired.contains(&[9; 32]), success && cause >= 2);
            assert!(h.current.as_ref().is_none_or(|c| c.record.id != id));
        }
    }
}
/// The earlier pairing stays as it was, with its retry.
#[test]
fn void_during_save_keeps_an_earlier_pairing() {
    for cause in 0..3 {
        let mut h = Host::default();
        let first = pair(&mut h, 1, 0);
        let _token = grant(h.saved(t(0), first, Some(Token::default())));
        let again = pair(&mut h, 2, 0);
        match cause {
            0 => {
                h.set_access(false);
                h.set_access(true);
            }
            1 => {
                h.revoke(h.current.as_ref().unwrap().record.id);
            }
            _ => h.withdraw_save(),
        }
        assert!(matches!(
            h.saved(t(0), again, Some(Token::default())),
            Ok(Outcome::Withdraw { stop: None, .. })
        ));
        assert!(h.is_paired([9; 32]));
        let x = h.begin(t(0), retry(1, 9), None).unwrap();
        let _token = grant(h.resolve(t(0), x, proof(9), true));
        assert!(h.begin(t(0), retry(2, 9), None).is_err());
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
    h.pairing_changed([9; 32], true).unwrap();
    assert!(h.kept.is_empty());
}
/// The Host can wait between granting a retry and answering it.
#[test]
fn a_granted_retry_can_be_repeated_until_superseded() {
    let mut h = Host::default();
    let first = pair(&mut h, 1, 0);
    let _token = grant(h.saved(t(0), first, Some(Token::default())));
    let attempt = [1; 16];
    for _ in 0..6 {
        let x = h.begin(t(0), retry(1, 1), None).unwrap();
        assert_eq!(x.retries(), Some(attempt));
        let _token = grant(h.resolve(t(0), x, proof(1), true));
        assert_eq!(h.retry_device(attempt), Some([9; 32]));
        for _ in 0..6 {
            let _token = grant(h.granted(t(0), attempt));
        }
    }
    let next = pair(&mut h, 2, 0);
    let _token = grant(h.saved(t(0), next, Some(Token::default())));
    assert!(matches!(
        h.granted(t(0), attempt),
        Err(Error::RetryUnknown)
    ));
    assert_eq!(h.retry_device(attempt), None);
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
    let (_, code) = h.create(t(0), LongTerm, false).unwrap();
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
            .begin(t(0), Start::from_request(&r, retry).unwrap(), None)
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
            let Ok(Outcome::Save {
                guard: id,
                kind: Kind::App,
                ..
            }) = result
            else {
                panic!()
            };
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
        h.pairing_changed(a, true).unwrap();
        h.pairing_changed(b, true).unwrap();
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
            2 => {
                h.pairing_changed(a, false).unwrap();
            }
            3 => assert_eq!(h.set_access(false), Some(old)),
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
        assert_eq!(h.open_guest(t(GAP), key, &g.0, true), Open::TakenOver);
        live(h.open_guest(t(GAP), key, &g.0, false));
        assert_eq!(
            h.open_paired(t(GAP), a, true, false),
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
    h.pairing_changed(a, true).unwrap();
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
    assert_eq!(h.revoke(code), (Revocation::Done, Some(live_id)));
    h.closed(t(0), live_id);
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
    h.pairing_changed([9; 32], false).unwrap();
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

#[test]
fn regression_forced_cleanup() {
    for how in 0..5 {
        let mut h = Host::default();
        let g = guest(&mut h, 1);
        let code = h.current.as_ref().unwrap().record.id;
        h.pairing_changed([2; 32], true).unwrap();
        let old = live(h.open_guest(t(0), [1; 32], &g.0, false));
        match how {
            0 => {
                h.end_guest([1; 32]);
            }
            1 => {
                h.revoke(code);
            }
            2 => {
                h.set_access(false);
                h.set_access(true);
            }
            3 => {
                h.resumed(t(0), t(1));
            }
            _ => {
                h.pairing_changed([1; 32], false).unwrap();
            }
        }
        assert!(!h.accepts_input(old));
        assert!(h.create(t(1), LongTerm, false).is_err());
        assert_eq!(h.open_paired(t(1), [2; 32], false, false), Open::Busy);
        h.closed(t(2), old);
        assert!(h.create(t(2), LongTerm, false).is_ok());
        live(h.open_paired(t(2), [2; 32], false, false));
    }
}
#[test]
fn regression_paused_cleanup() {
    for action in 0..3 {
        let mut h = Host::default();
        let g = guest(&mut h, 1);
        let a = [2; 32];
        h.pairing_changed(a, true).unwrap();
        let old = live(h.open_guest(t(0), [1; 32], &g.0, false));
        let Open::StopGuest { reservation, .. } = h.open_paired(t(0), a, false, true) else {
            panic!()
        };
        if action == 0 {
            h.set_access(false);
            h.set_access(true);
        }
        if action == 1 {
            assert_eq!(h.resumed(t(1), t(2)), Some(old));
        }
        if action != 2 {
            assert!(!h.reservation_live(t(2), reservation));
        }
        if action == 2 {
            assert_eq!(h.open_guest(t(GAP), [1; 32], &g.0, false), Open::Busy);
            assert_eq!(h.open_guest(t(GAP + 1), [1; 32], &g.0, false), Open::Denied);
        }
        h.closed(t(GAP + 1), reservation);
        assert!(!h.accepts_input(old) && !h.accepts_input(reservation));
        assert_eq!(h.open_paired(t(GAP + 1), a, false, false), Open::Busy);
        assert!(h.create(t(GAP + 1), LongTerm, false).is_err());
        assert_eq!(h.closed(t(GAP + 2), old), None);
        live(h.open_paired(t(GAP + 2), a, false, false));
    }
}
#[test]
fn regression_reclaim_exchange() {
    let mut h = Host::default();
    h.create(t(0), Temporary, false).unwrap();
    for _ in 0..3 {
        drop(h.begin(t(0), start(1), None).unwrap())
    }
    assert!(h.begin(t(1), start(2), None).is_ok());
    assert_eq!(h.attempts(), Some((4, 0)));
    for _ in 4..10 {
        drop(h.begin(t(1), start(2), None).unwrap());
    }
    h.tick(t(1));
    assert_eq!(h.attempts(), None);
}
#[test]
fn regression_reclaim_save() {
    let mut h = Host::default();
    pair(&mut h, 1, 0);
    h.tick(t(MINUTE));
    assert!(h.pending.is_none());
    let check = h.take_disk_check().unwrap();
    assert!(check.key == [9; 32] && !check.withdrawn);
    assert!(h.take_disk_check().is_none());
    assert_eq!(
        h.finish_disk_check(&check, DiskResult::Restored),
        Err(Error::Refused)
    );
    h.finish_disk_check(&check, DiskResult::Removed).unwrap();
    h.create(t(MINUTE), LongTerm, false).unwrap();
    let x = h.begin(t(MINUTE), start(2), None).unwrap();
    assert!(matches!(
        h.resolve(t(MINUTE), x, proof(9), true),
        Ok(Outcome::Save { .. })
    ));
}
#[test]
fn regression_pass_cap() {
    let mut h = Host::default();
    for _ in 0..256 {
        h.issue_pass(t(0)).unwrap();
    }
    assert_eq!(h.issue_pass(t(1)).err(), Some(Error::Busy));
    assert!(h.issue_pass(t(MINUTE)).is_ok());
}
#[test]
fn regression_remove_guest() {
    let mut h = Host::default();
    let g = guest(&mut h, 1);
    live(h.open_guest(t(0), [1; 32], &g.0, false));
    h.pairing_changed([1; 32], false).unwrap();
    h.tick(t(100 * LIFE));
    assert!(h.guest([1; 32]).is_none());
}
#[test]
fn guard_rejects_guest_and_holds_removed_desktop() {
    let mut h = Host::default();
    let _g = guest(&mut h, 1);
    assert_eq!(h.check_pairing([1; 32]), Err(Error::Refused));
    assert_eq!(h.pairing_changed([1; 32], true), Err(Error::Refused));
    let a = [2; 32];
    h.pairing_changed(a, true).unwrap();
    let old = live(h.open_paired(t(0), a, false, false));
    assert_eq!(h.pairing_changed(a, false).unwrap(), Some(old));
    assert!(!h.accepts_input(old));
    assert!(h.create(t(0), LongTerm, false).is_err());
    h.closed(t(1), old);
    assert!(h.create(t(1), LongTerm, false).is_ok());
}
#[test]
fn browser_save_and_request_binding() {
    use deskpane_code::{Client, Connection, Request};
    use deskpane_protocol::code::Bytes;
    use iroh_base::SecretKey;
    for swap in [false, true] {
        let mut h = Host::default();
        let (_, code) = h.create(t(0), LongTerm, false).unwrap();
        let conn = || {
            Connection::new(
                SecretKey::from_bytes(&[1; 32]).public(),
                SecretKey::from_bytes(&[2; 32]).public(),
                Bytes([3; 32]),
            )
        };
        let (client, msg) =
            Client::start(conn(), Code::parse(&code.grouped()).unwrap(), None).unwrap();
        let other = Request::parse(
            conn(),
            deskpane_protocol::code::Message::decode(&msg.frame().unwrap()).unwrap(),
        )
        .unwrap();
        let req = Request::parse(conn(), msg).unwrap();
        let start = Start::from_request(if swap { &other } else { &req }, false).unwrap();
        assert!(start.peer == *req.peer().unwrap().as_bytes());
        let x = h.begin(t(0), start, None).unwrap();
        let (server, msg) = req.answer(x.credential()).unwrap();
        let msg = client
            .check(msg)
            .unwrap()
            .finish("Browser".into(), Kind::Browser, None)
            .unwrap();
        let result = h.finish(t(0), x, Some(server.verify(msg).unwrap()), true);
        if swap {
            assert!(matches!(result, Err(Error::Refused)))
        } else {
            assert!(matches!(
                result,
                Ok(Outcome::Save {
                    kind: Kind::Browser,
                    ..
                })
            ))
        }
    }
}

#[test]
fn retry_ends_unclaimed_attempt_even_after_device_restart() {
    for (purpose, peer) in [(Temporary, 1), (LongTerm, 9)] {
        let mut h = Host::default();
        h.create(t(0), purpose, false).unwrap();
        let x = h.begin(t(0), start(1), None).unwrap();
        let before = h.attempts();
        assert!(matches!(
            h.begin(t(0), retry(1, peer), None),
            Err(Error::RetryUnknown)
        ));
        assert_eq!(h.attempts(), before);
        assert!(matches!(
            h.resolve(t(1), x, proof(peer), true),
            Err(Error::Refused)
        ));
        assert!(h.pending.is_none() && h.guests.is_empty());
    }
}
fn over_tls(n: u8, peer: u8, retry: bool) -> Start {
    Start {
        peer: [peer; 32],
        tls: true,
        retry,
        ..start(n)
    }
}
#[test]
fn tls_never_admits_a_visitor_and_keeps_the_code() {
    let mut h = Host::default();
    h.create(t(0), Temporary, true).unwrap();
    for n in 1..=6 {
        let mut p = proof(n);
        p.as_mut().unwrap().desktop_capable = false;
        let x = h.begin(t(0), over_tls(n, n, false), None).unwrap();
        assert!(matches!(
            h.resolve(t(0), x, p, true),
            Err(Error::DirectRequired)
        ));
        assert_eq!(h.attempts(), Some((0, 0)));
    }
    let x = h.begin(t(0), start(7), None).unwrap();
    let _token = grant(h.resolve(t(0), x, proof(7), true));
}
#[test]
fn tls_retry_is_found_by_its_attempt_and_answers_only_the_device() {
    let mut h = Host::default();
    h.create(t(0), LongTerm, false).unwrap();
    let x = h.begin(t(0), over_tls(1, 20, false), None).unwrap();
    let Ok(Outcome::Save { guard, device, .. }) = h.resolve(t(0), x, proof(9), true) else {
        panic!()
    };
    assert_eq!(device, [9; 32]);
    assert!(h.waiting_for_save(&over_tls(1, 21, true)));
    assert!(!h.waiting_for_save(&retry(1, 9)));
    grant(h.saved(t(0), guard, Some(Token::default())));
    let code = h.attempts();

    // The same key over QUIC is another device.
    assert!(matches!(
        h.begin(t(0), retry(1, 9), None),
        Err(Error::RetryUnknown)
    ));
    // Another device uses up an attempt of this result and nothing else.
    for n in 1..=4 {
        let x = h.begin(t(0), over_tls(1, 30 + n, true), None).unwrap();
        assert!(matches!(
            h.resolve(t(0), x, proof(8), true),
            Err(Error::RetryUnknown)
        ));
        assert_eq!(h.kept[&[1; 16]].failures, n);
    }
    let x = h.begin(t(0), over_tls(1, 40, true), None).unwrap();
    let _token = grant(h.resolve(t(0), x, proof(9), true));
    assert_eq!(h.kept[&[1; 16]].failures, 4);
    let x = h.begin(t(0), over_tls(1, 41, true), None).unwrap();
    assert!(h.resolve(t(0), x, None, true).is_err());
    assert!(matches!(
        h.begin(t(0), over_tls(1, 42, true), None),
        Err(Error::RetryUnknown)
    ));
    assert_eq!(h.attempts(), code);
}
#[test]
fn tls_retry_shows_its_entry_before_it_learns_anything() {
    let mut h = Host::default();
    let number = Number::canonical("482913053").unwrap();
    h.create(t(0), LongTerm, false).unwrap();
    let x = h.begin(t(0), over_tls(1, 20, false), None).unwrap();
    let Ok(Outcome::Save { guard, .. }) = h.resolve(t(0), x, proof(9), true) else {
        panic!()
    };
    let retry = |attempt, entry| Start {
        outside: true,
        entry,
        ..over_tls(attempt, 21, true)
    };
    for attempt in [1, 2] {
        for entry in [Entry::Lan, Entry::Pass([0; 32]), Entry::Number(number)] {
            let mut s = retry(attempt, entry);
            assert!(matches!(
                h.check_entry(t(0), &mut s, None),
                Err(Error::Refused)
            ));
            assert!(matches!(h.begin(t(0), s, None), Err(Error::Refused)));
        }
    }
    // A pass counts once and lasts while its request waits for the save.
    let pass = h.issue_pass(t(0)).unwrap();
    let mut s = retry(1, Entry::Pass(pass));
    h.check_entry(t(0), &mut s, None).unwrap();
    assert!(h.waiting_for_save(&s));
    grant(h.saved(t(0), guard, Some(Token::default())));
    let x = h.begin(t(0), s, None).unwrap();
    let _token = grant(h.resolve(t(0), x, proof(9), true));
    let mut again = retry(1, Entry::Pass(pass));
    assert!(matches!(
        h.check_entry(t(0), &mut again, None),
        Err(Error::Refused)
    ));
    // The limit on running checks comes first as well.
    let pass = h.issue_pass(t(0)).unwrap();
    let running: Vec<_> = (0..3)
        .map(|_| {
            let s = Start {
                entry: Entry::Checked,
                ..retry(1, Entry::Lan)
            };
            h.begin(t(0), s, None).unwrap()
        })
        .collect();
    let mut s = retry(2, Entry::Pass(pass));
    assert!(matches!(
        h.check_entry(t(0), &mut s, None),
        Err(Error::Busy)
    ));
    drop(running);
    h.check_entry(t(0), &mut s, None).unwrap();
    assert!(matches!(h.begin(t(0), s, None), Err(Error::RetryUnknown)));
}
#[test]
fn retry_ends_waiting_proof() {
    let mut h = Host::default();
    let guard = pair(&mut h, 1, 0);
    let x = h.begin(t(0), start(2), None).unwrap();
    let Ok(Outcome::Wait(v)) = h.resolve(t(0), x, proof(8), true) else {
        panic!()
    };
    assert!(matches!(
        h.begin(t(0), retry(2, 8), None),
        Err(Error::RetryUnknown)
    ));
    assert!(h.saved(t(1), guard, None).is_err());
    assert!(matches!(h.admit(t(1), v, true), Err(Error::Refused)));
}
#[test]
fn retry_waits_for_claimed_device_after_restart() {
    for success in [true, false] {
        let mut h = Host::default();
        let guard = pair(&mut h, 1, 0);
        assert!(matches!(
            h.begin(t(0), retry(1, 9), None),
            Err(Error::WaitForSave)
        ));
        assert_eq!(
            h.saved(t(1), guard, success.then(Token::default)).is_ok(),
            success
        );
        let r = h.begin(t(2), retry(1, 9), None);
        if success {
            let _token = grant(h.resolve(t(2), r.unwrap(), proof(9), true));
        } else {
            assert!(matches!(r, Err(Error::RetryUnknown)))
        }
    }
}
#[test]
fn abandoned_save_voids_only_its_code() {
    let mut h = Host::default();
    drop(pair(&mut h, 1, 0));
    h.tick(t(1));
    assert!(h.current.is_none());
}
#[test]
fn revoke_detects_abandoned_writer() {
    let mut h = Host::default();
    drop(pair(&mut h, 1, 0));
    let id = h.current.as_ref().unwrap().record.id;
    assert_eq!(h.revoke(id).0, Revocation::CheckDisk);
    let check = h.take_disk_check().unwrap();
    assert!(check.withdrawn && check.key == [9; 32]);
}

#[test]
fn abandoned_writer_preserves_replacement_and_reports_withdrawal() {
    let mut h = Host::default();
    let guard = pair(&mut h, 1, 0);
    let old = h.current.as_ref().unwrap().record.id;
    let replacement = h.create(t(1), Temporary, false).unwrap().0;
    assert_eq!(h.revoke(old).0, Revocation::Pending);
    drop(guard);
    let check = h.take_disk_check().unwrap();
    assert!(check.key == [9; 32] && check.withdrawn && check.code == old);
    assert_eq!(h.current.as_ref().unwrap().record.id, replacement);
}
#[test]
fn revoke_sees_a_check_in_progress() {
    let mut h = Host::default();
    drop(pair(&mut h, 1, 0));
    let id = h.current.as_ref().unwrap().record.id;
    let _check = h.take_disk_check().unwrap();
    assert_eq!(h.revoke(id).0, Revocation::CheckDisk);
}
#[test]
fn a_device_under_check_cannot_pair() {
    let mut h = Host::default();
    drop(pair(&mut h, 1, 0));
    let _check = h.take_disk_check().unwrap();
    assert!(h.check_pairing([9; 32]).is_err());
    h.create(t(0), LongTerm, false).unwrap();
    let x = h.begin(t(0), start(2), None).unwrap();
    assert!(!matches!(
        h.resolve(t(0), x, proof(9), true),
        Ok(Outcome::Save { .. })
    ));
}
#[test]
fn disk_restoration_rechecks_locked_state() {
    for action in 0..4 {
        let mut h = Host::default();
        let key = [9; 32];
        h.pairing_changed(key, true).unwrap();
        drop(pair(&mut h, 1, 0));
        let check = h.take_disk_check().unwrap();
        assert!(h.pairing_changed(key, true).is_err());
        assert_eq!(h.open_paired(t(1), key, false, false), Open::Denied);
        match action {
            0 => {}
            1 => {
                h.pairing_changed(key, false).unwrap();
            }
            2 => {
                h.set_access(false);
                h.set_access(true);
            }
            _ => assert_eq!(h.revoke(check.code).0, Revocation::CheckDisk),
        }
        let result = h.finish_disk_check(&check, DiskResult::Restored);
        if action == 0 {
            result.unwrap();
            live(h.open_paired(t(2), key, false, false));
        } else {
            assert_eq!(result, Err(Error::Refused));
            assert!(h.check_pairing(key).is_err());
            drop(check);
            let check = h.take_disk_check().unwrap();
            assert!(check.withdrawn);
            h.finish_disk_check(&check, DiskResult::Removed).unwrap();
            assert_eq!(h.revoke(check.code).0, Revocation::Done);
            assert!(h.finish_disk_check(&check, DiskResult::Restored).is_err());
            assert_eq!(h.open_paired(t(2), key, false, false), Open::Denied);
        }
        assert!(h.check_pairing(key).is_ok());
    }
}

#[test]
fn review_resume_after_disconnect() {
    let mut h = Host::default();
    let g = guest(&mut h, 1);
    let id = live(h.open_guest(t(0), [1; 32], &g.0, false));
    h.disconnected(t(LIFE), id);
    h.resumed(t(1000), t(LIFE));
    assert!(h.guest([1; 32]).is_none());
}

#[test]
fn resume_never_backdates_a_guest_before_admission() {
    // On platforms where the monotonic clock stops, admission can share
    // the last tick's monotonic millisecond even after a long sleep.
    let last = t(1000);
    for admitted in [
        Time {
            mono_ms: 1000,
            unix_ms: 3000,
        },
        Time {
            mono_ms: 1000,
            unix_ms: LIFE,
        },
        t(LIFE),
    ] {
        for opened in [false, true] {
            let mut h = Host::default();
            let token = guest_at(&mut h, 1, admitted);
            let key = [1; 32];
            if opened {
                live(h.open_guest(admitted, key, &token.0, false));
            }
            let after = |ms| Time {
                mono_ms: admitted.mono_ms + ms,
                unix_ms: admitted.unix_ms + ms,
            };
            if let Some(id) = h.resumed(last, after(100)) {
                h.closed(after(100), id);
            }
            h.tick(after(GAP));
            assert!(h.guest(key).is_some());
            h.tick(after(GAP + 1));
            assert!(h.guest(key).is_none());
        }
    }
}

#[test]
fn admission_between_tick_and_sleep_still_counts_sleep() {
    let mut h = Host::default();
    let admitted = t(100);
    let token = guest_at(&mut h, 1, admitted);
    let id = live(h.open_guest(admitted, [1; 32], &token.0, false));
    let wake = Time {
        mono_ms: 101,
        unix_ms: 100 + GAP + 1,
    };
    h.disconnected(wake, id);
    h.resumed(t(0), wake);
    assert!(h.guest([1; 32]).is_none());
}
