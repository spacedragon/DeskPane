//! A device pairs again, and the new pairing is stopped after its rename but
//! before it is accepted. The earlier pairing must survive that.
use super::*;
use crate::config::{HostState, PairedClient};
use tokio::sync::oneshot;

/// Holds the connection open until the answer is there.
struct Reply {
    ep: Endpoint,
    _conn: deskpane_iroh::Connection,
    _tx: deskpane_iroh::SendStream,
    rx: deskpane_iroh::RecvStream,
    code: String,
    attempt: [u8; 16],
}

impl Reply {
    async fn get(&mut self) -> Message {
        read(&mut self.rx).await.ok().unwrap()
    }

    /// Closes the connection. The rest is what a client needs to retry.
    fn lose(self) -> (Endpoint, String, [u8; 16]) {
        (self.ep, self.code, self.attempt)
    }
}

/// Asks again for the result of an attempt.
async fn retry(f: &Fixture, attempt: &(Endpoint, String, [u8; 16])) -> Message {
    let (ep, code, attempt) = attempt;
    let retry = Some((*attempt, Purpose::LongTerm));
    f.exchange_kind(ep, code, retry, None, Kind::App).await.1
}

fn unknown(reply: Message) -> bool {
    matches!(
        reply,
        Message::CodeError {
            reason: Reason::RetryUnknown
        }
    )
}

/// Enters a new code for this device and leaves the answer to the caller.
async fn enter(f: &Fixture, device: &deskpane_iroh::SecretKey) -> Reply {
    let code = f.rt.create_code(Purpose::LongTerm, false).await.unwrap();
    let ep = endpoint().await;
    let (conn, mut tx, rx, verified) = start_exchange(f, &ep, &code).await;
    let attempt = verified.attempt();
    let finish = verified
        .finish("App".into(), Kind::App, Some(device))
        .unwrap();
    write(&mut tx, finish).await.ok().unwrap();
    Reply {
        ep,
        _conn: conn,
        _tx: tx,
        rx,
        code: code.to_string(),
        attempt,
    }
}

fn disk(f: &Fixture) -> Vec<PairedClient> {
    f.rt.store.read_current().unwrap().paired_clients
}

async fn listed(f: &Fixture) -> Vec<PairedClient> {
    f.rt.state.lock().await.paired_clients.clone()
}

/// An endpoint that proves the key of the device itself.
async fn own_endpoint(device: &deskpane_iroh::SecretKey) -> Endpoint {
    Endpoint::builder(presets::Minimal)
        .secret_key(device.clone())
        .clear_ip_transports()
        .bind_addr((std::net::Ipv4Addr::LOCALHOST, 0))
        .unwrap()
        .relay_mode(RelayMode::Disabled)
        .bind()
        .await
        .unwrap()
}

/// Whether the device gets in with this token.
async fn admitted(f: &Fixture, device: &deskpane_iroh::SecretKey, token: &str) -> bool {
    let ep = own_endpoint(device).await;
    matches!(
        f.desktop(&ep, token, true, false).await.1,
        MessageBody::Welcome(_)
    )
}

/// The next Host, which knows only what is on disk.
async fn restart(mut f: Fixture) -> Fixture {
    let store = f.rt.store.clone();
    let state = store.load_state().unwrap();
    drop(f._server);
    f.rt = Arc::new(HostRuntime::new(
        store,
        state,
        f.desktop.clone(),
        true,
        None,
    ));
    f._server = IrohServer::start_with_options(f.rt.clone(), 0, true)
        .await
        .unwrap()
        .unwrap();
    let (id, port) =
        f.rt.codes()
            .endpoint
            .and_then(|ep| ep.location(std::net::Ipv4Addr::LOCALHOST.into()))
            .unwrap();
    f.addr = EndpointAddr::new(id).with_ip_addr(([127, 0, 0, 1], port).into());
    f
}

/// One pairing with settings of its own, and a second one that is on disk but
/// not accepted yet. It goes on when `resume` is used.
struct Again {
    f: Fixture,
    device: deskpane_iroh::SecretKey,
    id: String,
    /// How the first pairing can be fetched again.
    first: (Endpoint, String, [u8; 16]),
    old: PairedClient,
    new: PairedClient,
    resume: oneshot::Sender<()>,
}

async fn again() -> (Again, Reply) {
    again_on(Fixture::new().await).await
}

async fn again_on(f: Fixture) -> (Again, Reply) {
    let device = deskpane_iroh::SecretKey::generate();
    let id = deskpane_iroh::device_id(device.public());
    let mut reply = enter(&f, &device).await;
    token(reply.get().await);
    let first = reply.lose();
    assert!(f.rt.set_file_transfer_enabled(&id, false).await.unwrap());
    let old = disk(&f).remove(0);
    assert!(old.terminal_enabled && !old.file_transfer_enabled);
    let (tx, committed) = oneshot::channel();
    *f.rt.saves.committed.lock().unwrap() = Some(tx);
    let reply = enter(&f, &device).await;
    let resume = committed.await.unwrap();
    let new = disk(&f).remove(0);
    assert!(new.auth_token != old.auth_token);
    // Not listed before it is accepted.
    assert!(listed(&f).await == [old.clone()]);
    (
        Again {
            f,
            device,
            id,
            first,
            old,
            new,
            resume,
        },
        reply,
    )
}

fn refused(reply: Message) -> bool {
    matches!(
        reply,
        Message::CodeError {
            reason: Reason::Refused
        }
    )
}

#[tokio::test]
async fn stopping_a_code_after_the_save_brings_the_earlier_pairing_back() {
    for access_off in [false, true] {
        for rollback_fails in [false, true] {
            let (
                Again {
                    f,
                    device,
                    id,
                    first,
                    old,
                    new,
                    resume,
                },
                mut reply,
            ) = again().await;
            #[cfg(target_os = "linux")]
            let consent = {
                let name = crate::config::sha256_hex(id.as_bytes());
                let path = f._dir.path().join("portal").join(name);
                std::fs::write(&path, "consent").unwrap();
                path
            };
            let off = access_off.then(|| {
                let rt = f.rt.clone();
                tokio::spawn(async move { rt.set_control_enabled(false).await })
            });
            if access_off {
                timeout(Duration::from_secs(30), async {
                    while f.rt.state.lock().await.control_enabled {
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .unwrap();
            } else {
                assert_eq!(
                    f.rt.revoke_code().await,
                    deskpane_host_core::Revocation::Pending
                );
            }
            if rollback_fails {
                f.rt.store.fail_next_write();
            }
            resume.send(()).unwrap();
            assert!(refused(reply.get().await));
            if let Some(off) = off {
                off.await.unwrap().unwrap();
            }
            f.rt.saves_idle().await;
            if rollback_fails {
                // Reading the refused pairing from disk must not hide the other.
                assert!(disk(&f) == [new.clone()]);
                f.rt.refresh_state().await.unwrap();
                assert!(listed(&f).await == [old.clone()]);
                f.rt.synchronize().await.unwrap();
            }
            assert!(f.rt.unsaved.lock().unwrap().is_empty());
            assert!(disk(&f) == [old.clone()] && listed(&f).await == [old.clone()]);
            assert!(f.rt.codes().host.is_paired(key(&id)));
            assert_eq!(
                f.rt.revoke_code().await,
                deskpane_host_core::Revocation::Done
            );
            #[cfg(target_os = "linux")]
            assert!(
                consent.exists(),
                "the earlier pairing still needs its consent"
            );
            if access_off {
                f.rt.set_control_enabled(true).await.unwrap();
            }
            assert!(token(retry(&f, &first).await) == old.auth_token);
            assert!(admitted(&f, &device, &old.auth_token).await);
            let f = restart(f).await;
            assert!(!admitted(&f, &device, &new.auth_token).await);
            assert!(admitted(&f, &device, &old.auth_token).await);
        }
    }
}

#[tokio::test]
async fn removing_the_device_meanwhile_leaves_neither_pairing() {
    for after_a_failed_rollback in [false, true] {
        let (
            Again {
                f,
                device,
                id,
                first,
                old,
                new,
                resume,
            },
            mut reply,
        ) = again().await;
        let remove = {
            let (rt, id) = (f.rt.clone(), id.clone());
            async move { rt.revoke_client(&id).await }
        };
        if after_a_failed_rollback {
            f.rt.revoke_code().await;
            f.rt.store.fail_next_write();
            resume.send(()).unwrap();
            assert!(refused(reply.get().await));
            f.rt.saves_idle().await;
            assert!(disk(&f) == [new.clone()]);
            assert!(remove.await.unwrap());
        } else {
            let remove = tokio::spawn(remove);
            timeout(Duration::from_secs(30), async {
                while !listed(&f).await.is_empty() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            resume.send(()).unwrap();
            assert!(refused(reply.get().await));
            assert!(remove.await.unwrap().unwrap());
        }
        assert!(f.rt.unsaved.lock().unwrap().is_empty());
        assert!(disk(&f).is_empty() && listed(&f).await.is_empty());
        assert!(!f.rt.codes().host.is_paired(key(&id)));
        assert!(unknown(retry(&f, &first).await));
        let f = restart(f).await;
        assert!(!admitted(&f, &device, &old.auth_token).await);
        assert!(!admitted(&f, &device, &new.auth_token).await);
    }
}

#[tokio::test]
async fn an_earlier_pairing_does_not_replace_a_newer_one() {
    let (
        Again {
            f,
            device,
            first,
            old,
            new,
            resume,
            ..
        },
        mut reply,
    ) = again().await;
    // Another process, which has the state file to itself at this point.
    let other = HostStore::new(f._dir.path()).unwrap();
    let mut state: HostState = other.load_state().unwrap();
    let newest = PairedClient {
        auth_token: "newest".into(),
        ..new.clone()
    };
    state.paired_clients = vec![newest.clone()];
    other.save_state(&state).unwrap();
    f.rt.revoke_code().await;
    resume.send(()).unwrap();
    assert!(refused(reply.get().await));
    f.rt.saves_idle().await;
    assert!(disk(&f) == [newest.clone()] && listed(&f).await == [newest.clone()]);
    // The first token no longer works, so nobody may get it again.
    assert!(unknown(retry(&f, &first).await));
    let f = restart(f).await;
    assert!(!admitted(&f, &device, &old.auth_token).await);
    assert!(!admitted(&f, &device, &new.auth_token).await);
    assert!(admitted(&f, &device, &newest.auth_token).await);
}

#[tokio::test]
async fn an_earlier_pairing_returns_without_what_was_withdrawn_meanwhile() {
    let (
        Again {
            f, id, old, resume, ..
        },
        mut reply,
    ) = again().await;
    let withdraw = {
        let (rt, id) = (f.rt.clone(), id.clone());
        tokio::spawn(async move { rt.set_terminal_enabled(&id, false).await })
    };
    timeout(Duration::from_secs(30), async {
        while listed(&f).await[0].terminal_enabled {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    f.rt.revoke_code().await;
    resume.send(()).unwrap();
    assert!(refused(reply.get().await));
    assert!(withdraw.await.unwrap().unwrap());
    let expected = PairedClient {
        terminal_enabled: false,
        ..old
    };
    assert!(disk(&f) == [expected.clone()] && listed(&f).await == [expected]);
}

/// Unlike a client that only lost the answer, which can still fetch it.
#[tokio::test]
async fn disconnecting_after_the_save_brings_the_earlier_pairing_back() {
    use crate::local::{LocalHost, Request};
    for disconnect in [false, true] {
        let managed = Fixture::configured(None, true).await;
        let (
            Again {
                f,
                device,
                old,
                new,
                resume,
                ..
            },
            reply,
        ) = again_on(managed).await;
        if disconnect {
            let panel = LocalHost::new(f.rt.clone(), String::new(), None, || None);
            panel.apply(Request::Disconnect {}).await.unwrap();
        }
        let second = reply.lose();
        resume.send(()).unwrap();
        f.rt.saves_idle().await;
        let kept = if disconnect { &old } else { &new };
        assert!(disk(&f) == [kept.clone()] && listed(&f).await == [kept.clone()]);
        let answer = retry(&f, &second).await;
        if disconnect {
            assert!(unknown(answer));
        } else {
            assert!(token(answer) == new.auth_token);
        }
        let f = restart(f).await;
        assert_eq!(admitted(&f, &device, &old.auth_token).await, disconnect);
        assert_eq!(admitted(&f, &device, &new.auth_token).await, !disconnect);
    }
}

/// The Host claims the code and saves the pairing in separate steps. The hook
/// runs between them, when the state lock is free.
#[tokio::test]
async fn a_disconnect_right_after_the_claim_is_not_missed() {
    use crate::local::{LocalHost, Request};
    let f = Fixture::configured(None, true).await;
    let device = deskpane_iroh::SecretKey::generate();
    let (done, disconnected) = oneshot::channel();
    let runtime = f.rt.clone();
    *f.rt.saves.claimed.lock().unwrap() = Some(Box::new(move || {
        assert!(runtime.codes().host.pending_code().is_some());
        std::thread::spawn(move || {
            let panel = LocalHost::new(runtime, String::new(), None, || None);
            let local = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            local.block_on(panel.apply(Request::Disconnect {})).unwrap();
        })
        .join()
        .unwrap();
        done.send(()).unwrap();
    }));
    let reply = enter(&f, &device).await;
    disconnected.await.unwrap();
    timeout(Duration::from_secs(30), async {
        while f.rt.codes().host.pending_code().is_some() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    f.rt.saves_idle().await;
    assert!(disk(&f).is_empty() && listed(&f).await.is_empty());
    assert!(unknown(retry(&f, &reply.lose()).await));
}

/// More retries than an attempt has. None of them may count while the device is
/// not settled, whichever key asks. The next one waits for `settle`.
async fn retries_wait(
    f: &Fixture,
    device: &deskpane_iroh::SecretKey,
    attempt: (Endpoint, String, [u8; 16]),
    settle: impl std::future::Future<Output = ()>,
) -> Message {
    let by_device = (own_endpoint(device).await, attempt.1.clone(), attempt.2);
    let impatient = |on| {
        f.rt.saves
            .impatient
            .store(on, std::sync::atomic::Ordering::Relaxed)
    };
    impatient(true);
    for _ in 0..3 {
        for attempt in [&attempt, &by_device] {
            assert!(matches!(
                retry(f, attempt).await,
                Message::CodeError {
                    reason: Reason::Busy
                }
            ));
        }
    }
    impatient(false);
    let answer = retry(f, &by_device);
    tokio::pin!(answer);
    tokio::select! {
        _ = &mut answer => panic!("answered before the device was settled"),
        () = tokio::time::sleep(Duration::from_millis(200)) => (),
    }
    tokio::join!(answer, settle).0
}

#[tokio::test]
async fn a_retry_waits_for_the_cleanup_after_an_accepted_pairing() {
    let (
        Again {
            f,
            device,
            first,
            new,
            resume,
            ..
        },
        reply,
    ) = again().await;
    let second = reply.lose();
    let (tx, accepted) = oneshot::channel();
    *f.rt.saves.accepted.lock().unwrap() = Some(tx);
    resume.send(()).unwrap();
    let finish = accepted.await.unwrap();
    assert!(disk(&f) == [new.clone()] && listed(&f).await == [new.clone()]);
    // This one can never succeed again, so it need not wait.
    assert!(unknown(retry(&f, &first).await));
    let answer = retries_wait(&f, &device, second, async { finish.send(()).unwrap() }).await;
    assert!(token(answer) == new.auth_token);
}

#[tokio::test]
async fn a_retry_waits_for_a_rollback_that_failed_at_first() {
    let (
        Again {
            f,
            device,
            first,
            old,
            new,
            resume,
            ..
        },
        mut reply,
    ) = again().await;
    f.rt.revoke_code().await;
    f.rt.store.fail_next_write();
    resume.send(()).unwrap();
    assert!(refused(reply.get().await));
    f.rt.saves_idle().await;
    assert!(disk(&f) == [new.clone()]);
    assert!(unknown(retry(&f, &reply.lose()).await));
    // The running Host tries this again every second.
    let again = async { f.rt.synchronize().await.unwrap() };
    let answer = retries_wait(&f, &device, first, again).await;
    assert!(token(answer) == old.auth_token);
    assert!(disk(&f) == [old.clone()]);
}
