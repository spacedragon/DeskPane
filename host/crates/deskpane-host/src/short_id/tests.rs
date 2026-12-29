use super::*;
use crate::{config::HostStore, desktop::mock::MockDesktopBackend, iroh_server::IrohServer};
use deskpane_code::{Client, Code};
use deskpane_iroh::{iroh::endpoint::presets, Endpoint, EndpointAddr, RelayMode};
use deskpane_protocol::{code::Entry, Capabilities, MessageBody, WireMessage};
use tokio::time::timeout;

struct Fixture {
    _dir: tempfile::TempDir,
    _server: IrohServer,
    rt: Arc<HostRuntime>,
    addr: EndpointAddr,
}
impl Fixture {
    async fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let store = HostStore::new(dir.path()).unwrap();
        let mut state = store.load_state().unwrap();
        state.host_name = "Test\u{200e} host".into();
        store.save_state(&state).unwrap();
        let rt = Arc::new(HostRuntime::new(
            store,
            state,
            Arc::new(MockDesktopBackend::default()),
            true,
            None,
        ));
        let server = IrohServer::start_with_options(rt.clone(), 0, true)
            .await
            .unwrap()
            .unwrap();
        let (id, port) = rt
            .pairing_codes
            .lock()
            .unwrap()
            .endpoint
            .and_then(|ep| ep.location(std::net::Ipv4Addr::LOCALHOST.into()))
            .unwrap();
        let addr = EndpointAddr::new(id).with_ip_addr(([127, 0, 0, 1], port).into());
        Self {
            _dir: dir,
            _server: server,
            rt,
            addr,
        }
    }
    fn pass(&self) -> Entry {
        Entry::Pass(Bytes(
            self.rt
                .pairing_codes
                .lock()
                .unwrap()
                .host
                .issue_pass(now())
                .unwrap(),
        ))
    }
    async fn exchange(
        &self,
        ep: &Endpoint,
        code: &str,
        retry: Option<([u8; 16], Purpose)>,
        entry: Option<Entry>,
    ) -> ([u8; 16], Message) {
        let conn = ep.connect(self.addr.clone(), ALPN).await.unwrap();
        let mut export = Bytes([0; 32]);
        conn.export_keying_material(&mut export.0, deskpane_code::EXPORTER_LABEL, b"")
            .unwrap();
        let context = Connection::new(conn.remote_id(), ep.id(), export);
        let code = Code::parse(code).unwrap();
        let (client, start) = match retry {
            None => Client::start(context, code, entry),
            Some((attempt, purpose)) => Client::retry(context, code, purpose, attempt),
        }
        .unwrap();
        let (mut tx, mut rx) = conn.open_bi().await.unwrap();
        write(&mut tx, start).await.ok().unwrap();
        let reply = read(&mut rx).await.ok().unwrap();
        if matches!(reply, Message::CodeError { .. }) {
            return ([0; 16], reply);
        }
        let verified = client.check(reply).unwrap();
        let attempt = verified.attempt();
        let finish = verified
            .finish("Visitor".into(), Kind::Browser, None)
            .unwrap();
        write(&mut tx, finish).await.ok().unwrap();
        (attempt, read(&mut rx).await.ok().unwrap())
    }
    async fn desktop(
        &self,
        ep: &Endpoint,
        token: &str,
        take: bool,
        auto: bool,
    ) -> (deskpane_iroh::Connection, MessageBody) {
        let conn = ep
            .connect(self.addr.clone(), deskpane_iroh::ALPN)
            .await
            .unwrap();
        let (mut tx, mut rx) = conn.open_bi().await.unwrap();
        let hello = WireMessage::v1(MessageBody::Hello(Hello {
            client_id: deskpane_iroh::device_id(ep.id()),
            client_name: "Test".into(),
            auth_token: token.into(),
            capabilities: Capabilities::default(),
            session: None,
        }));
        let mut v = serde_json::to_value(hello).unwrap();
        v["payload"]["take_over"] = take.into();
        v["payload"]["automatic"] = auto.into();
        v["payload"]["capabilities"]["guest_takeover"] = true.into();
        write_json(&mut tx, v).await.unwrap();
        let msg = deskpane_protocol::read_message(&mut rx)
            .await
            .unwrap()
            .unwrap();
        tokio::spawn(async move {
            let _ = rx.read_to_end(65536).await;
            drop(tx);
        });
        (conn, msg.body)
    }
}
async fn endpoint() -> Endpoint {
    Endpoint::builder(presets::Minimal)
        .clear_ip_transports()
        .bind_addr((std::net::Ipv4Addr::LOCALHOST, 0))
        .unwrap()
        .relay_mode(RelayMode::Disabled)
        .bind()
        .await
        .unwrap()
}
fn token(msg: Message) -> String {
    let Message::CodeResult {
        host_name, token, ..
    } = msg
    else {
        panic!("expected grant")
    };
    assert_eq!(host_name, "Test host");
    token.0.clone()
}
#[tokio::test]
async fn guest_end_during_directory_wait() {
    use tokio::io::{AsyncBufReadExt, BufReader};
    let f = Fixture::new().await;
    let ep = endpoint().await;
    let code = f.rt.create_code(Purpose::Temporary, false).await.unwrap();
    let visit = token(f.exchange(&ep, &code, None, Some(f.pass())).await.1);
    let (_conn, reply) = f.desktop(&ep, &visit, false, false).await;
    assert!(matches!(reply, MessageBody::Welcome(_)));
    let (release, wait) = tokio::sync::oneshot::channel::<String>();
    let mut pending: Option<crate::directory::ChangeReply> =
        Some(Box::pin(async { wait.await.unwrap() }));
    let input = format!("guest-end {}\n", deskpane_iroh::device_id(ep.id()));
    let mut lines = BufReader::new(input.as_bytes()).lines();
    let line = timeout(
        Duration::from_secs(1),
        crate::cli::next_command(&mut lines, true, &mut pending),
    )
    .await
    .unwrap()
    .unwrap()
    .unwrap();
    f.rt.end_session(Some(&crate::cli::revoke_id(&line).unwrap()))
        .await;
    assert!(f.rt.state.lock().await.temporary.is_empty());
    assert!(pending.is_some());
    release.send("Number unchanged.".into()).unwrap();
    assert_eq!(pending.unwrap().await, "Number unchanged.");
}

#[tokio::test]
async fn cancel_legacy_window_preserves_guest_reconnect() {
    let f = Fixture::new().await;
    let ep = endpoint().await;
    let code = f.rt.create_code(Purpose::Temporary, false).await.unwrap();
    let visit = token(f.exchange(&ep, &code, None, Some(f.pass())).await.1);
    let (conn, result) = f.desktop(&ep, &visit, false, false).await;
    assert!(matches!(result, MessageBody::Welcome(_)));
    conn.close(0u32.into(), b"");
    timeout(Duration::from_secs(5), async {
        while f.rt.active_session_client_id.lock().await.is_some() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let legacy =
        f.rt.start_pairing_window(None, crate::pairing::CODE_TTL)
            .await;
    assert_eq!(legacy.len(), 6);
    assert_eq!(
        f.rt.revoke_code().await,
        deskpane_host_core::Revocation::Done
    );
    assert!(f
        .rt
        .pairing_codes
        .lock()
        .unwrap()
        .redeem(&legacy, false)
        .is_err());
    assert!(matches!(
        f.desktop(&ep, &visit, false, false).await.1,
        MessageBody::Welcome(_)
    ));
}

#[tokio::test]
async fn review_pause_allows_paired_viewers() {
    let f = Fixture::new().await;
    let ep = endpoint().await;
    let code = f.rt.create_code(Purpose::LongTerm, false).await.unwrap();
    let saved = token(f.exchange(&ep, &code, None, Some(f.pass())).await.1);
    f.rt.set_control_enabled(false).await.unwrap();
    let (conn, reply) = f.desktop(&ep, &saved, false, true).await;
    assert!(matches!(reply, MessageBody::Welcome(w) if !w.control_enabled));
    conn.close(0u32.into(), b"");
    timeout(Duration::from_secs(3), async {
        while f.rt.active_session_client_id.lock().await.is_some() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    f.rt.set_control_enabled(true).await.unwrap();
    let (_conn, reply) = f.desktop(&ep, &saved, false, true).await;
    assert!(matches!(reply, MessageBody::Welcome(w) if w.control_enabled));
}

#[tokio::test]
async fn pause_forgets_guest_before_same_endpoint_returns() {
    for legacy in [false, true] {
        let f = Fixture::new().await;
        let ep = endpoint().await;
        let id = deskpane_iroh::device_id(ep.id());
        let code = f.rt.create_code(Purpose::Temporary, false).await.unwrap();
        let visitor = token(f.exchange(&ep, &code, None, Some(f.pass())).await.1);
        let (_first, response) = f.desktop(&ep, &visitor, false, false).await;
        assert!(matches!(response, MessageBody::Welcome(_)));
        f.rt.set_control_enabled(false).await.unwrap();
        f.rt.set_control_enabled(true).await.unwrap();
        timeout(Duration::from_secs(3), async {
            while f.rt.active_session_client_id.lock().await.is_some() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        assert!(matches!(
            f.desktop(&ep, &visitor, false, false).await.1,
            MessageBody::Error(_)
        ));
        let new = if legacy {
            let secret = f.rt.offer_session().await.unwrap();
            f.rt.redeem_session(&id, "Browser", &secret)
                .await
                .unwrap()
                .auth_token
                .unwrap()
        } else {
            let code = f.rt.create_code(Purpose::LongTerm, false).await.unwrap();
            token(f.exchange(&ep, &code, None, Some(f.pass())).await.1)
        };
        assert!(matches!(
            f.desktop(&ep, &new, false, false).await.1,
            MessageBody::Welcome(_)
        ));
    }
}

#[tokio::test]
async fn quic_retry_and_takeover() {
    timeout(Duration::from_secs(40), async {
        let f = Fixture::new().await;
        let guest = endpoint().await;
        let paired = endpoint().await;
        let code = f.rt.create_code(Purpose::LongTerm, false).await.unwrap();
        let (attempt, result) = f.exchange(&paired, &code, None, Some(f.pass())).await;
        let saved = token(result);
        let reopened = f.rt.store.load_state().unwrap();
        assert_eq!(reopened.paired_clients[0].kind, Kind::Browser);
        assert!(!reopened.paired_clients[0].terminal_enabled);
        let (_, retry) = f
            .exchange(&paired, &code, Some((attempt, Purpose::LongTerm)), None)
            .await;
        assert!(saved == token(retry));
        let code = f.rt.create_code(Purpose::Temporary, false).await.unwrap();
        let (_, result) = f.exchange(&guest, &code, None, Some(f.pass())).await;
        let ephemeral = token(result);
        assert!(f.rt.store.load_state().unwrap().temporary.is_empty());
        let (_first, response) = f.desktop(&guest, &ephemeral, false, false).await;
        assert!(matches!(response, MessageBody::Welcome(_)));
        assert!(f.rt.create_code(Purpose::LongTerm, false).await.is_none());
        assert!(f
            .rt
            .start_pairing_window(None, Duration::from_secs(30))
            .await
            .is_empty());
        let (_, response) = f.desktop(&paired, &saved, true, true).await;
        assert!(matches!(response, MessageBody::Error(_)));
        let (_second, response) = f.desktop(&paired, &saved, true, false).await;
        assert!(matches!(response, MessageBody::Welcome(_)));
        let (_, response) = f.desktop(&guest, &ephemeral, false, true).await;
        assert!(matches!(response,MessageBody::Error(e) if e.message=="taken_over"));
    })
    .await
    .unwrap()
}
#[tokio::test]
async fn quic_failed_save_and_pending_revoke() {
    timeout(Duration::from_secs(40), async {
        let f = Fixture::new().await;
        let ep = endpoint().await;
        let code = f.rt.create_code(Purpose::LongTerm, false).await.unwrap();
        f.rt.store.fail_next_write();
        let (_, error) = f.exchange(&ep, &code, None, Some(f.pass())).await;
        assert!(matches!(
            error,
            Message::CodeError {
                reason: Reason::Refused
            }
        ));
        let started = f.rt.store.stall_next_save();
        let save = f.exchange(&ep, &code, None, Some(f.pass()));
        let revoke = async {
            let release = started.await.unwrap();
            assert_eq!(
                f.rt.revoke_code().await,
                deskpane_host_core::Revocation::Pending
            );
            release.send(()).unwrap();
        };
        let ((_, error), _) = tokio::join!(save, revoke);
        assert!(matches!(
            error,
            Message::CodeError {
                reason: Reason::Refused
            }
        ));
        assert!(f.rt.store.load_state().unwrap().paired_clients.is_empty());
    })
    .await
    .unwrap()
}

#[tokio::test]
#[ignore = "requires deploy/directory in local Miniflare"]
async fn local_directory_and_number_retry() {
    use deskpane_host_core::directory::{Reporter, Update};
    let port: u16 = std::env::var("DESKPANE_DIRECTORY_TEST_PORT")
        .unwrap()
        .parse()
        .unwrap();
    let url = format!("http://127.0.0.1:{port}/v1/host");
    let f = Fixture::new().await;
    let secret = deskpane_iroh::load_secret(&f.rt.store.dir().join("host_iroh.key")).unwrap();
    let path = f.rt.store.dir().join("snapshot.json");
    let client = crate::directory::client().unwrap();
    let mut reporter = Reporter::default();
    reporter.observe(now(), Some("https://relay.example.org/"), false);
    let ep = endpoint().await;
    let code = f.rt.create_code(Purpose::Temporary, false).await.unwrap();
    let mut original = None;
    let mut first = None;
    for turn in 0..5 {
        if turn != 0 {
            assert!(reporter.change(now()))
        }
        let mut report = reporter.poll(now(), &secret, true, true).unwrap();
        assert!(crate::directory::save(&path, &reporter).await);
        let reply = crate::directory::put(&client, &url, std::mem::take(&mut report.body))
            .await
            .unwrap();
        let update = reporter.complete(now(), report, reply);
        assert!(crate::directory::save(&path, &reporter).await);
        let number = reporter.number().unwrap();
        f.rt.pairing_codes.lock().unwrap().number = Some(number);
        match turn {
            0 => {
                first = Some(number);
                let (id, response) = f
                    .exchange(
                        &ep,
                        &code,
                        None,
                        Some(Entry::Number(number.digits().into())),
                    )
                    .await;
                original = Some((id, token(response)));
            }
            1 => {
                assert_ne!(first, Some(number));
                let (id, expected) = original.take().unwrap();
                let (_, retry) = f
                    .exchange(&ep, &code, Some((id, Purpose::Temporary)), None)
                    .await;
                assert!(token(retry) == expected);
            }
            4 => assert!(matches!(update, Update::ChangeLimited { .. })),
            _ => assert!(matches!(update, Update::Changed(_))),
        }
        // Lose local quota history before the last request to exercise the server limit.
        if turn == 3 {
            let mut snapshot: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
            snapshot["changes"] = 0.into();
            reporter = Reporter::restore(&serde_json::to_vec(&snapshot).unwrap()).unwrap();
            reporter.observe(now(), Some("https://relay.example.org/"), false);
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn locate_uses_only_the_tls_peer_address_family() {
    use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
    let f = Fixture::new().await;
    let v4 = SocketAddr::from((Ipv4Addr::LOCALHOST, 41001));
    let v6 = SocketAddr::from((Ipv6Addr::LOCALHOST, 41002));
    for sockets in [vec![v6, v4], vec![v4], vec![v6], vec![]] {
        f.rt.pairing_codes.lock().unwrap().endpoint =
            crate::pairing::CodeEndpoint::from_sockets(f.addr.id, &sockets);
        for peer in [v4, v6] {
            let (mut client, mut host) = tokio::io::duplex(512);
            write_json(
                &mut client,
                serde_json::json!({"version":1,"type":"locate","payload":{}}),
            )
            .await
            .unwrap();
            assert!(initial(&mut host, &f.rt, Some(peer.ip())).await.unwrap().is_none());
            let mut data = vec![0; client.read_u32().await.unwrap() as usize];
            client.read_exact(&mut data).await.unwrap();
            let reply: serde_json::Value = serde_json::from_slice(&data).unwrap();
            assert_eq!(reply["type"], "location");
            let payload = &reply["payload"];
            if sockets.contains(&peer) {
                assert_eq!(payload["key"], f.addr.id.to_string());
                assert_eq!(payload["port"], peer.port());
                assert!(payload["pass"].is_string());
            } else {
                assert_eq!(payload, &serde_json::json!({}));
            }
        }
    }
}

#[tokio::test]
async fn locate_exhaustion_and_frame_limit() {
    let f = Fixture::new().await;
    let (mut tx, mut rx) = tokio::io::duplex(256);
    tx.write_u32(2049).await.unwrap();
    assert!(read(&mut rx).await.is_err());
    for _ in 0..256 {
        let _ = f.pass();
    }
    for i in 0..21 {
        write_json(
            &mut tx,
            serde_json::json!({"version":1,"type":"locate","payload":{}}),
        )
        .await
        .unwrap();
        assert!(
            initial(&mut rx, &f.rt, Some(std::net::Ipv4Addr::LOCALHOST.into()))
                .await
                .unwrap()
                .is_none()
        );
        if i == 20 {
            assert!(timeout(Duration::from_millis(10), tx.read_u32())
                .await
                .is_err());
            break;
        }
        let n = tx.read_u32().await.unwrap();
        let mut data = vec![0; n as usize];
        tx.read_exact(&mut data).await.unwrap();
        let v: serde_json::Value = serde_json::from_slice(&data).unwrap();
        assert_eq!(v["payload"]["key"], f.addr.id.to_string());
        assert_eq!(
            v["payload"]["port"],
            f.addr.ip_addrs().next().unwrap().port()
        );
        assert!(v["payload"].get("pass").is_none());
    }
}

#[tokio::test]
async fn live_number_tracks_dispatch_instead_of_disk_latency() {
    use deskpane_code::Number;
    use deskpane_host_core::directory::{Reply, Reporter};
    use std::cell::Cell;
    let old = Number::canonical("482913053").unwrap();
    let new = Number::canonical("100000006").unwrap();
    for (reply, expected, timeout) in [
        (Reply::BadRequest, Some(old), false),
        (Reply::Accepted(new), Some(new), false),
        (Reply::Unavailable(0), None, false),
        (Reply::Accepted(new), Some(old), true),
    ] {
        let f = Fixture::new().await;
        let key = deskpane_iroh::SecretKey::generate();
        let mut r = Reporter::default();
        r.observe(now(), Some("https://relay.example.org/"), false);
        let initial = r.poll(now(), &key, true, true).unwrap();
        r.complete(now(), initial, Reply::Accepted(old));
        f.rt.pairing_codes.lock().unwrap().number = Some(old);
        assert!(r.change(now()));
        let report = r.poll(now(), &key, false, false).unwrap();
        let writes = &Cell::new(0);
        let sent = Cell::new(false);
        let (tx, _rx) = tokio::sync::oneshot::channel();
        let until = tokio::time::Instant::now()
            + if timeout {
                Duration::from_millis(10)
            } else {
                Duration::from_secs(45)
            };
        let f = &f;
        crate::directory::run_report(
            &mut r,
            report,
            Some((until, &tx)),
            |data| async move {
                // Hold each save open until a new QUIC client tries the live number.
                let first = writes.get() == 0;
                if first && timeout {
                    tokio::time::sleep_until(until).await;
                }
                let live = if first { Some(old) } else { expected };
                let current = f.rt.pairing_codes.lock().unwrap().number;
                assert_eq!(current, live);
                assert_eq!(
                    Reporter::restore(&data).unwrap().usable_number(),
                    if first { None } else { expected }
                );
                let ep = endpoint().await;
                let code = f.rt.create_code(Purpose::Temporary, false).await.unwrap();
                let entry = Entry::Number(live.unwrap_or(old).digits().into());
                let result = f.exchange(&ep, &code, None, Some(entry)).await.1;
                assert_eq!(matches!(result, Message::CodeResult { .. }), live.is_some());
                writes.set(writes.get() + 1);
                true
            },
            async {
                let current = f.rt.pairing_codes.lock().unwrap().number;
                assert_eq!(current, None);
                sent.set(true);
                Ok(reply)
            },
            &f.rt,
        )
        .await;
        assert_eq!(sent.get(), !timeout);
        assert_eq!(writes.get(), 2);
    }
}
