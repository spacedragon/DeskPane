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
        Self::with_relay(None).await
    }
    async fn with_relay(relay: Option<deskpane_iroh::RelayUrl>) -> Self {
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
        if let Some(url) = &relay {
            std::fs::write(
                dir.path().join("iroh.json"),
                serde_json::json!({"relay_url":url.to_string(),"directory_url":"off"}).to_string(),
            )
            .unwrap();
        }
        let server = IrohServer::start_with_options(rt.clone(), 0, relay.is_none())
            .await
            .unwrap()
            .unwrap();
        let (id, port) = rt.pairing_codes.lock().unwrap().endpoint.unwrap();
        let addr = if let Some(url) = relay {
            timeout(Duration::from_secs(8), async {
                while server.status().relay_url.is_none() {
                    tokio::time::sleep(Duration::from_millis(25)).await
                }
            })
            .await
            .unwrap();
            EndpointAddr::new(id).with_relay_url(url)
        } else {
            EndpointAddr::new(id).with_ip_addr(([127, 0, 0, 1], port).into())
        };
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
        self.exchange_kind(ep, code, retry, entry, Kind::Browser)
            .await
    }
    async fn exchange_kind(
        &self,
        ep: &Endpoint,
        code: &str,
        retry: Option<([u8; 16], Purpose)>,
        entry: Option<Entry>,
        kind: Kind,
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
        let finish = verified.finish("Visitor".into(), kind, None).unwrap();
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
        let (release, wait) = tokio::sync::oneshot::channel();
        let old = {
            let mut c = f.rt.pairing_codes.lock().unwrap();
            c.cleanup = Some(wait);
            c.live.as_ref().unwrap().0
        };
        let takeover = f.desktop(&paired, &saved, true, false);
        tokio::pin!(takeover);
        assert!(timeout(Duration::from_millis(200), &mut takeover)
            .await
            .is_err());
        {
            let c = f.rt.pairing_codes.lock().unwrap();
            assert!(!c.host.accepts_input(old));
            assert!(c.reservation.is_some());
            assert!(!c.host.accepts_input(c.reservation.unwrap()));
        }
        let (_, competing) = f.desktop(&paired, &saved, true, false).await;
        assert!(matches!(competing, MessageBody::Error(_)));
        release.send(()).unwrap();
        let (_second, response) = takeover.await;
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
    let relay = std::env::var("DESKPANE_RELAY_TEST_PORT").ok().map(|p| {
        format!("http://127.0.0.1:{}/", p.parse::<u16>().unwrap())
            .parse::<deskpane_iroh::RelayUrl>()
            .unwrap()
    });
    let f = Fixture::with_relay(relay.clone()).await;
    let secret = deskpane_iroh::load_secret(&f.rt.store.dir().join("host_iroh.key")).unwrap();
    let path = f.rt.store.dir().join("snapshot.json");
    let client = crate::directory::client().unwrap();
    let mut reporter = Reporter::default();
    reporter.observe(now(), Some("https://relay.example.org/"), false);
    let ep = if let Some(url) = relay {
        // No client UDP transport: even a retry cannot migrate off relay.
        Endpoint::builder(presets::Minimal)
            .clear_ip_transports()
            .relay_mode(RelayMode::custom([url]))
            .bind()
            .await
            .unwrap()
    } else {
        endpoint().await
    };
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
async fn quic_two_clients_and_code_replacement() {
    let f = Fixture::new().await;
    let a = endpoint().await;
    let b = endpoint().await;
    let code = f.rt.create_code(Purpose::Temporary, false).await.unwrap();
    let (one, two) = tokio::join!(
        f.exchange(&a, &code, None, Some(f.pass())),
        f.exchange(&b, &code, None, Some(f.pass()))
    );
    let (winner, loser, ep) = if matches!(one.1, Message::CodeResult { .. }) {
        (one, two, &a)
    } else {
        (two, one, &b)
    };
    assert!(matches!(
        loser.1,
        Message::CodeError {
            reason: Reason::CodeUsed
        }
    ));
    let saved = token(winner.1);
    let _new = f.rt.create_code(Purpose::LongTerm, false).await.unwrap();
    let (_, retry) = f
        .exchange(ep, &code, Some((winner.0, Purpose::Temporary)), None)
        .await;
    assert!(token(retry) == saved);
    assert_eq!(
        f.rt.pairing_codes.lock().unwrap().host.attempts(),
        Some((0, 0))
    );
    assert!(!f
        .rt
        .start_pairing_window(None, Duration::from_secs(60))
        .await
        .is_empty());
    assert_eq!(f.rt.pairing_codes.lock().unwrap().host.attempts(), None);
    f.rt.create_code(Purpose::Temporary, false).await.unwrap();
    assert!(f.rt.pairing_codes.lock().unwrap().active.is_none());
}

#[tokio::test]
async fn quic_guest_arrives_during_save() {
    timeout(Duration::from_secs(25), async {
        let f = Fixture::new().await;
        let guest = endpoint().await;
        let device = endpoint().await;
        let temporary = f.rt.create_code(Purpose::Temporary, false).await.unwrap();
        let (_, response) = f.exchange(&guest, &temporary, None, Some(f.pass())).await;
        let visitor = token(response);
        let code = f.rt.create_code(Purpose::LongTerm, false).await.unwrap();
        let started = f.rt.store.stall_next_save();
        let save = f.exchange(&device, &code, None, Some(f.pass()));
        let arrive = async {
            let release = started.await.unwrap();
            let (connection, response) = timeout(
                Duration::from_secs(5),
                f.desktop(&guest, &visitor, false, false),
            )
            .await
            .unwrap();
            assert!(matches!(response, MessageBody::Welcome(_)));
            assert_eq!(f.rt.pairing_codes.lock().unwrap().host.attempts(), None);
            release.send(()).unwrap();
            connection
        };
        let ((_, result), _connection) = tokio::join!(save, arrive);
        let saved = token(result);
        let reopened = f.rt.store.load_state().unwrap();
        assert_eq!(reopened.paired_clients.len(), 1);
        assert!(reopened.paired_clients[0].auth_token == saved);
        assert!(reopened.temporary.is_empty());
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn resume_stops_input_and_expires_disconnected_visits() {
    let f = Fixture::new().await;
    let ep = endpoint().await;
    let code = f.rt.create_code(Purpose::Temporary, false).await.unwrap();
    let (_, reply) = f.exchange(&ep, &code, None, Some(f.pass())).await;
    let (_connection, response) = f.desktop(&ep, &token(reply), false, false).await;
    assert!(matches!(response, MessageBody::Welcome(_)));
    let mut c = f.rt.pairing_codes.lock().unwrap();
    let last = now();
    let mut after = last;
    after.unix_ms += 301_000;
    let old = c.host.resumed(last, after).unwrap();
    c.stop(Some(old));
    assert!(!c.host.accepts_input(old));
    assert!(c.host.guest(*ep.id().as_bytes()).is_none());
    assert!(c.host.guest_open());
}

async fn start_exchange(
    f: &Fixture,
    ep: &Endpoint,
    text: &str,
) -> (
    deskpane_iroh::Connection,
    impl AsyncWrite + Unpin,
    impl AsyncRead + Unpin,
    deskpane_code::Verified,
) {
    let conn = ep.connect(f.addr.clone(), ALPN).await.unwrap();
    let mut export = Bytes([0; 32]);
    conn.export_keying_material(&mut export.0, deskpane_code::EXPORTER_LABEL, b"")
        .unwrap();
    let (client, start) = Client::start(
        Connection::new(conn.remote_id(), ep.id(), export),
        Code::parse(text).unwrap(),
        Some(f.pass()),
    )
    .unwrap();
    let (mut tx, mut rx) = conn.open_bi().await.unwrap();
    write(&mut tx, start).await.ok().unwrap();
    let verified = client.check(read(&mut rx).await.ok().unwrap()).unwrap();
    (conn, tx, rx, verified)
}

#[tokio::test]
async fn quic_retry_before_finish_and_during_disk_commit() {
    timeout(Duration::from_secs(25), async {
        let f = Fixture::new().await;
        let ep = endpoint().await;
        let code = f.rt.create_code(Purpose::LongTerm, false).await.unwrap();
        let (_conn, mut tx, mut rx, verified) = start_exchange(&f, &ep, &code).await;
        let (_, result) = f
            .exchange(
                &ep,
                &code,
                Some((verified.attempt(), Purpose::LongTerm)),
                None,
            )
            .await;
        assert!(matches!(
            result,
            Message::CodeError {
                reason: Reason::RetryUnknown
            }
        ));
        write(
            &mut tx,
            verified.finish("Test".into(), Kind::Browser, None).unwrap(),
        )
        .await
        .ok()
        .unwrap();
        assert!(matches!(
            read(&mut rx).await,
            Ok(Message::CodeError {
                reason: Reason::Refused
            })
        ));
        assert!(f.rt.store.load_state().unwrap().paired_clients.is_empty());

        let stalled = f.rt.store.stall_next_save();
        let (_conn, mut tx, mut rx, verified) = start_exchange(&f, &ep, &code).await;
        let attempt = verified.attempt();
        write(
            &mut tx,
            verified.finish("Test".into(), Kind::Browser, None).unwrap(),
        )
        .await
        .ok()
        .unwrap();
        let release = stalled.await.unwrap();
        let retry = f.exchange(&ep, &code, Some((attempt, Purpose::LongTerm)), None);
        tokio::pin!(retry);
        assert!(timeout(Duration::from_millis(100), &mut retry)
            .await
            .is_err());
        release.send(()).unwrap();
        let (_, retried) = retry.await;
        assert!(token(retried) == token(read(&mut rx).await.ok().unwrap()));
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn quic_device_key_survives_unconfirmed_second_pairing() {
    let f = Fixture::new().await;
    let device = deskpane_iroh::SecretKey::generate();
    let restart = Endpoint::builder(presets::Minimal)
        .secret_key(device.clone())
        .clear_ip_transports()
        .bind_addr((std::net::Ipv4Addr::LOCALHOST, 0))
        .unwrap()
        .relay_mode(RelayMode::Disabled)
        .bind()
        .await
        .unwrap();
    let code = f.rt.create_code(Purpose::LongTerm, false).await.unwrap();
    let fresh = endpoint().await;
    let (_conn, mut tx, mut rx, verified) = start_exchange(&f, &fresh, &code).await;
    let attempt = verified.attempt();
    write(
        &mut tx,
        verified
            .finish("Test app".into(), Kind::App, Some(&device))
            .unwrap(),
    )
    .await
    .ok()
    .unwrap();
    let first = token(read(&mut rx).await.ok().unwrap());
    let stored = f.rt.store.load_state().unwrap();
    assert_eq!(stored.paired_clients[0].kind, Kind::App);
    assert_eq!(
        stored.paired_clients[0].client_id,
        deskpane_iroh::device_id(device.public())
    );
    let new = f.rt.create_code(Purpose::LongTerm, false).await.unwrap();
    let second = endpoint().await;
    let (_conn, _tx, _rx, unconfirmed) = start_exchange(&f, &second, &new).await;
    let (_, result) = f
        .exchange(
            &restart,
            &new,
            Some((unconfirmed.attempt(), Purpose::LongTerm)),
            None,
        )
        .await;
    assert!(matches!(
        result,
        Message::CodeError {
            reason: Reason::RetryUnknown
        }
    ));
    let (_, result) = f
        .exchange_kind(
            &restart,
            &code,
            Some((attempt, Purpose::LongTerm)),
            None,
            Kind::App,
        )
        .await;
    assert!(token(result) == first);
    assert!(f.rt.store.load_state().unwrap().paired_clients[0].auth_token == first);
}
