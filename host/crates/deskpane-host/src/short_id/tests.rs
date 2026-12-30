use super::*;
use crate::{config::HostStore, desktop::mock::MockDesktopBackend, iroh_server::IrohServer};
use deskpane_code::{Client, Code};
use deskpane_iroh::{iroh::endpoint::presets, Endpoint, EndpointAddr, RelayMode};
use deskpane_protocol::{code::Entry, Capabilities, MessageBody, WireMessage};
use tokio::time::timeout;

mod pair_again;

struct Fixture {
    desktop: Arc<MockDesktopBackend>,
    audio: Arc<AudioProbe>,
    picture: Arc<Picture>,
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
        Self::configured(relay, false).await
    }
    async fn configured(relay: Option<deskpane_iroh::RelayUrl>, managed: bool) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let store = HostStore::new(dir.path()).unwrap();
        let mut state = store.load_state().unwrap();
        state.host_name = "Test\u{200e} host".into();
        store.save_state(&state).unwrap();
        let desktop = Arc::new(MockDesktopBackend::default());
        let mut runtime = HostRuntime::new(store, state, desktop.clone(), true, None);
        if managed {
            runtime.system_service = true;
            runtime.service_gate = Some(watch::channel(true).0);
            runtime.service_clipboard = Some(crate::service_clipboard::ServiceClipboard::new(
                true,
                || true,
            ));
        }
        let picture = Arc::new(Picture::default());
        let audio = Arc::new(AudioProbe::default());
        runtime.audio_stream_provider = Some(audio.clone());
        runtime.video_stream_provider = Some(picture.clone());
        let rt = Arc::new(runtime);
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
        let (id, port) = rt
            .codes()
            .endpoint
            .and_then(|ep| ep.location(std::net::Ipv4Addr::LOCALHOST.into()))
            .unwrap();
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
            desktop,
            audio,
            picture,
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
        let (conn, tx, mut rx, reply) = self.desktop_stream(ep, token, take, auto).await;
        tokio::spawn(async move {
            let _ = rx.read_to_end(65536).await;
            drop(tx);
        });
        (conn, reply)
    }

    async fn desktop_stream(
        &self,
        ep: &Endpoint,
        token: &str,
        take: bool,
        auto: bool,
    ) -> (
        deskpane_iroh::Connection,
        deskpane_iroh::SendStream,
        deskpane_iroh::RecvStream,
        MessageBody,
    ) {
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
        (conn, tx, rx, msg.body)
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
        for fail in [false, true] {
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
                if fail {
                    f.rt.store.fail_next_write();
                }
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
        }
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
    if let Some(url) = relay.clone() {
        background_directory(port, url).await;
    }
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
        f.rt.codes().number = reporter.usable_number();
        assert_eq!(f.rt.codes().number, Some(number));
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
        f.rt.codes().endpoint =
            crate::pairing::CodeEndpoint::from_sockets(f.addr.id, &sockets);
        for peer in [v4, v6] {
            let (mut client, mut host) = tokio::io::duplex(512);
            write_json(
                &mut client,
                serde_json::json!({"version":1,"type":"locate","payload":{}}),
            )
            .await
            .unwrap();
            assert!(initial(&mut host, &f.rt, Some(peer.ip()), None).await.unwrap().is_none());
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
                // The client can go on over TLS.
                assert!(payload["pass"].is_string());
                assert_eq!(payload.as_object().unwrap().len(), 1);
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
            initial(&mut rx, &f.rt, Some(std::net::Ipv4Addr::LOCALHOST.into()), None)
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
        for fail in [false, true] {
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
                if fail {
                    f.rt.store.fail_next_write();
                }
                release.send(()).unwrap();
                connection
            };
            let ((_, result), _connection) = tokio::join!(save, arrive);
            if fail {
                assert!(matches!(
                    result,
                    Message::CodeError {
                        reason: Reason::Refused
                    }
                ));
                assert!(f.rt.codes().host.attempts().is_none());
                assert!(f.rt.store.read_current().unwrap().paired_clients.is_empty());
                continue;
            }
            let saved = token(result);
            let reopened = f.rt.store.load_state().unwrap();
            assert_eq!(reopened.paired_clients.len(), 1);
            assert!(reopened.paired_clients[0].auth_token == saved);
            assert!(reopened.temporary.is_empty());
        }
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
    assert!(c.host.cleaning());
}

async fn start_exchange(
    f: &Fixture,
    ep: &Endpoint,
    text: &str,
) -> (
    deskpane_iroh::Connection,
    deskpane_iroh::SendStream,
    deskpane_iroh::RecvStream,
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

/// The Host dies right after the write, before anything could undo it.
#[tokio::test]
async fn quic_code_stopped_during_the_save_leaves_nothing_after_a_crash() {
    for paired_before in [false, true] {
        let f = Fixture::new().await;
        let device = deskpane_iroh::SecretKey::generate();
        let mut old = None;
        if paired_before {
            let code = f.rt.create_code(Purpose::LongTerm, false).await.unwrap();
            let ep = endpoint().await;
            let (_conn, mut tx, mut rx, verified) = start_exchange(&f, &ep, &code).await;
            let finish = verified.finish("App".into(), Kind::App, Some(&device));
            write(&mut tx, finish.unwrap()).await.ok().unwrap();
            old = Some(token(read(&mut rx).await.ok().unwrap()));
        }
        let code = f.rt.create_code(Purpose::LongTerm, false).await.unwrap();
        let ep = endpoint().await;
        let (_conn, mut tx, mut rx, verified) = start_exchange(&f, &ep, &code).await;
        let started = f.rt.store.stall_next_save();
        let finish = verified.finish("App".into(), Kind::App, Some(&device));
        write(&mut tx, finish.unwrap()).await.ok().unwrap();
        let release = started.await.unwrap();
        assert_eq!(
            f.rt.revoke_code().await,
            deskpane_host_core::Revocation::Pending
        );
        // Keep any rollback from finishing before the Host dies.
        let rollback = f.rt.store.stall_next_save();
        drop(release);
        f.rt.saves.disk.run(|| ()).await.unwrap();
        let saved = std::fs::read(f._dir.path().join("host_state.json")).unwrap();
        let saved: crate::config::HostState = serde_json::from_slice(&saved).unwrap();
        let tokens = |state: &crate::config::HostState| {
            let clients = state.paired_clients.iter();
            clients.map(|c| c.auth_token.clone()).collect::<Vec<_>>()
        };
        // Stopping the new code does not touch an earlier pairing.
        let expected = Vec::from_iter(old);
        assert!(tokens(&saved) == expected);
        drop(rollback);
        assert!(matches!(
            read(&mut rx).await,
            Ok(Message::CodeError {
                reason: Reason::Refused
            })
        ));
        f.rt.saves_idle().await;
        assert!(f.rt.unsaved.lock().unwrap().is_empty());
        assert!(tokens(&*f.rt.state.lock().await) == expected);
        assert_eq!(
            f.rt.revoke_code().await,
            deskpane_host_core::Revocation::Done
        );
    }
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

use crate::video_stream::{VideoSink, VideoStreamProducerHandle, VideoStreamProvider};
use deskpane_media_win::{
    EncodedVideoFrame, EncoderTier, StreamPipelineConfig, StreamPipelineEvent,
};
use deskpane_protocol::{
    read_message, write_message, InputEvent, InputEventMessage, KeyCode, VideoCodec, VideoPresented,
};

#[derive(Default)]
struct Picture(Arc<std::sync::Mutex<Option<Exit>>>, StopHook);
type StopHook = Arc<std::sync::Mutex<Option<Box<dyn FnOnce() + Send>>>>;
struct Exit(std::sync::mpsc::Receiver<()>);
impl Drop for Exit {
    fn drop(&mut self) {
        tokio::task::block_in_place(|| self.0.recv_timeout(Duration::from_secs(3))).unwrap();
    }
}
struct Capture(VideoSink, Arc<std::sync::Mutex<Option<Exit>>>, StopHook);
impl VideoStreamProducerHandle for Capture {
    fn sender_lifetime(&self) -> Option<Box<dyn Send>> {
        self.1.lock().unwrap().take().map(|l| Box::new(l) as _)
    }
    fn request_idr(&self) {
        self.frame();
    }
    fn stop(&self) {
        if let Some(stop) = self.2.lock().unwrap().take() {
            stop();
        }
    }
}
impl Capture {
    fn frame(&self) {
        self.0.push(StreamPipelineEvent::Frame(EncodedVideoFrame {
            recovery: Default::default(),
            codec: VideoCodec::H264,
            is_idr: true,
            capture_ts_us: 1,
            width: 1280,
            height: 720,
            annex_b: vec![0, 0, 0, 1, 0x65, 0x88, 0x84, 0x21],
        }));
    }
}
impl VideoStreamProvider for Picture {
    fn start_stream(
        &self,
        config: StreamPipelineConfig,
        sink: VideoSink,
    ) -> Result<Box<dyn VideoStreamProducerHandle>, String> {
        sink.push(StreamPipelineEvent::Started {
            stream_id: config.stream_id,
            codec: VideoCodec::H264,
            tier: EncoderTier::Nvenc,
            width: 1280,
            height: 720,
            fps: 30,
        });
        #[cfg(not(windows))]
        sink.push(StreamPipelineEvent::Capture {
            acquire: Default::default(),
            polled_at: std::time::Instant::now(),
            desktop_id: 7,
            idle: false,
            reused: false,
            wait_us: 0,
            convert_us: 0,
            encode_us: 0,
            target_bps: 6_000_000,
            rate: (true, Some(0)),
        });
        let capture = Capture(sink, self.0.clone(), self.1.clone());
        capture.frame();
        Ok(Box::new(capture))
    }
}

struct DataChannel {
    rtc: str0m::Rtc,
    socket: tokio::net::UdpSocket,
    id: str0m::channel::ChannelId,
}
impl DataChannel {
    async fn open(tx: &mut deskpane_iroh::SendStream, rx: &mut deskpane_iroh::RecvStream) -> Self {
        let socket = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let mut rtc = str0m::Rtc::builder()
            .set_crypto_provider(Arc::new(str0m::crypto::from_feature_flags()))
            .clear_codecs()
            .enable_h264(true)
            .enable_opus(true, false)
            .set_sctp_max_message_size(4096)
            .build(std::time::Instant::now());
        let mut changes = rtc.sdp_api();
        changes.add_media(
            str0m::media::MediaKind::Video,
            str0m::media::Direction::RecvOnly,
            None,
            None,
            None,
        );
        let id = changes.add_channel("deskpane-v1".into());
        let (offer, pending) = changes.apply().unwrap();
        write_message(
            tx,
            &WireMessage::v1(MessageBody::RtcOffer {
                sdp: offer.to_sdp_string(),
            }),
        )
        .await
        .unwrap();
        loop {
            match read_message(rx).await.unwrap().unwrap().body {
                MessageBody::RtcAnswer { sdp } => {
                    rtc.sdp_api()
                        .accept_answer(
                            pending,
                            str0m::change::SdpAnswer::from_sdp_string(&sdp).unwrap(),
                        )
                        .unwrap();
                    break;
                }
                MessageBody::RtcStop { .. } => panic!("offer refused"),
                _ => {}
            }
        }
        rtc.add_local_candidate(
            str0m::Candidate::host(socket.local_addr().unwrap(), "udp").unwrap(),
        )
        .unwrap();
        let mut client = Self { rtc, socket, id };
        assert_eq!(client.pump(true).await, b"ready");
        client
    }
    fn send(&mut self, body: &MessageBody) {
        assert!(self
            .rtc
            .channel(self.id)
            .unwrap()
            .write(false, &serde_json::to_vec(body).unwrap())
            .unwrap());
    }
    async fn pump(&mut self, wait: bool) -> Vec<u8> {
        use std::time::Instant;
        use str0m::{
            net::{Protocol, Receive},
            Event, Input, Output,
        };
        let mut buf = [0; 2048];
        loop {
            match self.rtc.poll_output().unwrap() {
                Output::Transmit(t) => {
                    self.socket
                        .send_to(&t.contents, t.destination)
                        .await
                        .unwrap();
                }
                Output::Event(Event::ChannelData(msg)) if wait && msg.id == self.id => {
                    return msg.data
                }
                Output::Event(_) => {}
                Output::Timeout(next) => {
                    if !wait {
                        return vec![];
                    }
                    tokio::select! {
                        _=tokio::time::sleep_until(next.into())=> self.rtc.handle_input(Input::Timeout(Instant::now())).unwrap(),
                        packet=self.socket.recv_from(&mut buf)=>{
                            let (n,source)=packet.unwrap();
                            let input=Input::Receive(Instant::now(),Receive{proto:Protocol::Udp,source,destination:self.socket.local_addr().unwrap(),contents:buf[..n].try_into().unwrap()});
                            if self.rtc.accepts(&input){self.rtc.handle_input(input).unwrap();}
                        }
                    }
                }
            }
        }
    }
}

#[derive(PartialEq)]
enum Ending {
    Takeover,
    Eof,
    WriteFailure,
    Heartbeat,
    Queued,
}

async fn input_takeover(direct: bool, ending: Ending) {
    use crate::desktop::mock::RecordedInput;
    use deskpane_protocol::{CaptureTarget, StartStream, StreamCursorMode};
    let f = Fixture::new().await;
    let (release, wait) = std::sync::mpsc::channel();
    if ending == Ending::Takeover {
        *f.picture.0.lock().unwrap() = Some(Exit(wait));
    }
    let guest = endpoint().await;
    let owner = endpoint().await;
    let code = f.rt.create_code(Purpose::LongTerm, false).await.unwrap();
    let saved = token(f.exchange(&owner, &code, None, Some(f.pass())).await.1);
    let code = f.rt.create_code(Purpose::Temporary, false).await.unwrap();
    let visitor = token(f.exchange(&guest, &code, None, Some(f.pass())).await.1);
    let conn = guest
        .connect(f.addr.clone(), deskpane_iroh::ALPN_V2)
        .await
        .unwrap();
    let (mut tx, mut rx) = conn.open_bi().await.unwrap();
    let caps = Capabilities {
        video_stream: true,
        video_visibility: true,
        desktop_input: direct,
        control_state: direct,
        webrtc_lan: direct,
        ..Default::default()
    };
    write_message(
        &mut tx,
        &WireMessage::v1(MessageBody::Hello(Hello {
            client_id: deskpane_iroh::device_id(guest.id()),
            client_name: "Guest".into(),
            auth_token: visitor,
            capabilities: caps,
            session: None,
        })),
    )
    .await
    .unwrap();
    let MessageBody::Welcome(w) = read_message(&mut rx).await.unwrap().unwrap().body else {
        panic!("no welcome")
    };
    assert!(w.capabilities.video_stream);
    assert_eq!(w.capabilities.webrtc_lan, direct);
    let mut rtc = if direct {
        Some(DataChannel::open(&mut tx, &mut rx).await)
    } else {
        None
    };
    write_message(
        &mut tx,
        &WireMessage::v1(MessageBody::StartStream(StartStream {
            policy: None,
            stream_id: 0,
            target: CaptureTarget::Display {
                display_id: "DISPLAY1".into(),
            },
            codec_prefs: vec![VideoCodec::H264],
            max_width: 1920,
            max_height: 1080,
            scale_factor: 1.0,
            max_fps: 30,
            cursor_mode: StreamCursorMode::RemoteOnly,
        })),
    )
    .await
    .unwrap();
    let (epoch, seq, input_epoch) = if let Some(dc) = rtc.as_mut() {
        let (_, epoch, seq, _): (u32, u32, u16, bool) =
            serde_json::from_slice(&dc.pump(true).await).unwrap();
        let input = loop {
            if let MessageBody::VideoHealth(h) = read_message(&mut rx).await.unwrap().unwrap().body
            {
                if h.epoch == epoch && h.latest.is_some() {
                    break h.input_epoch.unwrap();
                }
            }
        };
        (epoch, seq, input)
    } else {
        let (h, _) = deskpane_iroh::read_media_uni_frame(&mut conn.accept_uni().await.unwrap())
            .await
            .unwrap();
        (
            h.video_epoch().unwrap(),
            h.frame_seq,
            h.video_epoch().unwrap(),
        )
    };
    let (checked, mut result) = tokio::sync::oneshot::channel();
    let delayed = ending == Ending::Heartbeat;
    let (wake, delay) = std::sync::mpsc::channel();
    let rt = f.rt.clone();
    *f.desktop.on_key.lock().unwrap() = Some(Box::new(move || {
        let _ = checked.send(rt.pairing_codes.try_lock().is_ok());
        if delayed {
            tokio::task::block_in_place(|| delay.recv_timeout(Duration::from_secs(15)).unwrap());
        }
    }));
    let key = |seq| {
        let mut e = InputEventMessage::display(
            seq,
            InputEvent::Key {
                key: KeyCode::KeyA,
                pressed: true,
                repeat: false,
            },
        );
        e.video_epoch = Some(input_epoch);
        MessageBody::InputEvent(e)
    };
    for body in [
        MessageBody::VideoPresented(VideoPresented { epoch, seq }),
        key(1),
    ] {
        if let Some(dc) = rtc.as_mut() {
            dc.send(&body);
            dc.pump(false).await;
        } else {
            write_message(&mut tx, &WireMessage::v1(body))
                .await
                .unwrap();
        }
    }
    if delayed {
        assert!((&mut result).await.unwrap());
    }
    while !delayed && f.desktop.recorded_inputs().is_empty() {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    if matches!(
        ending,
        Ending::Eof | Ending::WriteFailure | Ending::Heartbeat
    ) {
        let (entered, blocked) = tokio::sync::oneshot::channel();
        let (resume, pause) = std::sync::mpsc::channel();
        let stall = Box::new(move || {
            let _ = entered.send(());
            tokio::task::block_in_place(|| {
                let _ = pause.recv_timeout(Duration::from_secs(25));
            });
        });
        if ending == Ending::Eof {
            *f.picture.1.lock().unwrap() = Some(stall);
            tx.finish().unwrap();
        } else if delayed {
            // Hold the session in key injection until the next tick has to
            // handle both the video lease and heartbeat expiring together.
            *f.desktop.on_key.lock().unwrap() = Some(stall);
            tokio::time::sleep(f.rt.heartbeat_timeout + Duration::from_millis(250)).await;
            wake.send(()).unwrap();
        } else {
            *f.desktop.on_key.lock().unwrap() = Some(stall);
            // Keep the connection and request stream alive. Only the
            // response stream fails while the host still holds KeyA.
            rx.stop(0u32.into()).unwrap();
            write_message(
                &mut tx,
                &WireMessage::v1(MessageBody::StopStream(deskpane_protocol::StopStream {
                    stream_id: 1,
                })),
            )
            .await
            .unwrap();
        }
        blocked.await.unwrap();
        let started =
            f.rt.codes()
                .host
                .guest(*guest.id().as_bytes())
                .unwrap()
                .disconnected_since();
        assert!(
            started.is_some(),
            "reconnect deadline must start before blocking cleanup"
        );
        tokio::time::sleep(Duration::from_secs(16)).await;
        assert!(f.rt.status().await.desktop_restart_required);
        assert!(f.rt.create_code(Purpose::LongTerm, false).await.is_none());
        resume.send(()).unwrap();
        while f.rt.active_session_client_id.lock().await.is_some() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(!f.rt.status().await.desktop_restart_required);
        assert_eq!(
            f.rt.codes()
                .host
                .guest(*guest.id().as_bytes())
                .unwrap()
                .disconnected_since()
                .unwrap()
                .mono_ms,
            started.unwrap().mono_ms
        );
        assert!(matches!(
            f.desktop(&owner, &saved, false, false).await.1,
            MessageBody::Welcome(_)
        ));
        assert!(matches!(
            f.desktop.recorded_inputs()[..],
            [
                RecordedInput::Key { pressed: true, .. },
                RecordedInput::Key { pressed: false, .. }
            ]
        ));
        return;
    }
    if ending == Ending::Queued {
        // The guest policy lock is already held here. Advance core ownership
        // synchronously just before the lease check, without closing transport.
        let (arrived, seen) = tokio::sync::oneshot::channel();
        let rt = f.rt.clone();
        let paired = *owner.id().as_bytes();
        f.rt.codes().before_input = Some(Box::new(move || {
            let mut codes = rt.codes();
            let Open::StopGuest { old, reservation } =
                codes.host.open_paired(now(), paired, false, true)
            else {
                panic!()
            };
            assert!(!codes.host.accepts_input(old));
            codes.host.closed(now(), reservation);
            let _ = arrived.send(());
        }));
        if let Some(dc) = rtc.as_mut() {
            dc.send(&key(2));
            dc.pump(false).await;
        } else {
            write_message(&mut tx, &WireMessage::v1(key(2)))
                .await
                .unwrap();
        }
        seen.await.unwrap();
        tx.finish().unwrap();
        while f.rt.active_session_client_id.lock().await.is_some() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(matches!(
            f.desktop.recorded_inputs()[..],
            [
                RecordedInput::Key { pressed: true, .. },
                RecordedInput::Key { pressed: false, .. }
            ]
        ));
        return;
    }
    for _ in 0..16 {
        write_message(
            &mut tx,
            &WireMessage::v1(MessageBody::StopStream(deskpane_protocol::StopStream {
                stream_id: 1,
            })),
        )
        .await
        .unwrap();
        loop {
            if matches!(read_message(&mut rx).await.unwrap().unwrap().body,
                MessageBody::VideoStreamStatus(status) if status.stream_id == 1 && status.state == deskpane_protocol::VideoStreamState::Stopped
            ) {
                break;
            }
        }
    }
    assert_eq!(f.rt.codes().tracked, 1 + usize::from(direct));
    let unlocked = result.await.unwrap();
    let takeover = f.desktop(&owner, &saved, true, false);
    tokio::pin!(takeover);
    assert!(timeout(Duration::from_millis(250), &mut takeover)
        .await
        .is_err());
    assert!(f.rt.codes().reservation.is_some());
    if let Some(dc) = rtc.as_mut() {
        dc.send(&key(2));
        dc.pump(false).await;
    } else {
        let _ = write_message(&mut tx, &WireMessage::v1(key(2))).await;
    }
    release.send(()).unwrap();
    let (_live, result) = takeover.await;
    assert!(unlocked, "input held the global pairing lock");
    assert!(matches!(result, MessageBody::Welcome(_)));
    assert!(matches!(
        f.desktop.recorded_inputs()[..],
        [
            RecordedInput::Key { pressed: true, .. },
            RecordedInput::Key { pressed: false, .. }
        ]
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn delayed_tick_starts_cleanup_before_key_release() {
    timeout(
        Duration::from_secs(40),
        input_takeover(false, Ending::Heartbeat),
    )
    .await
    .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn write_failure_starts_cleanup_before_key_release() {
    timeout(
        Duration::from_secs(35),
        input_takeover(false, Ending::WriteFailure),
    )
    .await
    .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clean_eof_starts_cleanup_before_producer_stop() {
    timeout(Duration::from_secs(35), input_takeover(false, Ending::Eof))
        .await
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn quic_input_takeover() {
    timeout(
        Duration::from_secs(15),
        input_takeover(false, Ending::Queued),
    )
    .await
    .unwrap();
    timeout(
        Duration::from_secs(15),
        input_takeover(false, Ending::Takeover),
    )
    .await
    .unwrap();
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires DESKPANE_LOOPBACK_ONLY=1 for isolated ICE"]
async fn rtc_input_takeover() {
    assert!(deskpane_iroh::loopback_only());
    timeout(
        Duration::from_secs(15),
        input_takeover(true, Ending::Queued),
    )
    .await
    .unwrap();
    timeout(
        Duration::from_secs(15),
        input_takeover(true, Ending::Takeover),
    )
    .await
    .unwrap();
}

#[derive(Default)]
struct AudioProbe(std::sync::atomic::AtomicBool);
impl crate::audio_stream::AudioStreamProvider for AudioProbe {
    fn start_stream(
        &self,
        _: deskpane_media_win::AudioCaptureConfig,
        _: tokio::sync::mpsc::Sender<deskpane_media_win::AudioPipelineEvent>,
    ) -> Result<Box<dyn crate::audio_stream::AudioStreamProducerHandle>, String> {
        self.0.store(true, std::sync::atomic::Ordering::Relaxed);
        Err("synthetic audio probe".into())
    }
}

#[tokio::test]
async fn quic_guest_audio_policy() {
    for audio in [false, true] {
        let f = Fixture::new().await;
        let guest = endpoint().await;
        let code = f.rt.create_code(Purpose::Temporary, audio).await.unwrap();
        let token = token(f.exchange(&guest, &code, None, Some(f.pass())).await.1);
        let conn = guest
            .connect(f.addr.clone(), deskpane_iroh::ALPN_V2)
            .await
            .unwrap();
        let (mut tx, mut rx) = conn.open_bi().await.unwrap();
        write_message(
            &mut tx,
            &WireMessage::v1(MessageBody::Hello(Hello {
                client_id: deskpane_iroh::device_id(guest.id()),
                client_name: "Guest".into(),
                auth_token: token,
                capabilities: Capabilities {
                    audio_stream: true,
                    ..Default::default()
                },
                session: None,
            })),
        )
        .await
        .unwrap();
        let MessageBody::Welcome(w) = read_message(&mut rx).await.unwrap().unwrap().body else {
            panic!("no welcome")
        };
        assert_eq!(w.capabilities.audio_stream, audio);
        write_message(
            &mut tx,
            &WireMessage::v1(MessageBody::StartAudioStream(
                serde_json::from_str("{}").unwrap(),
            )),
        )
        .await
        .unwrap();
        timeout(Duration::from_secs(3), async {
            loop {
                if let MessageBody::AudioStreamStatus(status) =
                    read_message(&mut rx).await.unwrap().unwrap().body
                {
                    assert_eq!(
                        status.state == deskpane_protocol::AudioStreamState::Starting,
                        audio
                    );
                    break;
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(f.audio.0.load(std::sync::atomic::Ordering::Relaxed), audio);
    }
}

#[tokio::test]
async fn stale_removal_after_watcher_and_repair() {
    let f = Fixture::new().await;
    let ep = endpoint().await;
    let id = deskpane_iroh::device_id(ep.id());
    let code = f.rt.create_code(Purpose::LongTerm, false).await.unwrap();
    let old = token(f.exchange(&ep, &code, None, Some(f.pass())).await.1);
    f.rt.store.fail_next_write();
    assert!(f.rt.revoke_client(&id).await.is_err());
    let retry = f.rt.unsaved_revocations(&id).pop().unwrap();
    f.rt.synchronize().await.unwrap();
    let code = f.rt.create_code(Purpose::LongTerm, false).await.unwrap();
    let new = token(f.exchange(&ep, &code, None, Some(f.pass())).await.1);
    f.rt.persist(retry).await.unwrap();
    assert!(f.rt.store.read_current().unwrap().paired_clients[0].auth_token == new);
    assert!(matches!(
        f.desktop(&ep, &old, false, false).await.1,
        MessageBody::Error(_)
    ));
    assert!(matches!(
        f.desktop(&ep, &new, false, false).await.1,
        MessageBody::Welcome(_)
    ));
}

#[tokio::test]
async fn quic_restart_forgets_visits() {
    let mut f = Fixture::new().await;
    let owner = endpoint().await;
    let guest = endpoint().await;
    let code = f.rt.create_code(Purpose::LongTerm, false).await.unwrap();
    let saved = token(f.exchange(&owner, &code, None, Some(f.pass())).await.1);
    let code = f.rt.create_code(Purpose::Temporary, false).await.unwrap();
    let visitor = token(f.exchange(&guest, &code, None, Some(f.pass())).await.1);
    let state = f.rt.store.read_current().unwrap();
    let data = serde_json::to_string(&state).unwrap();
    assert!(
        !data.contains(&visitor)
            && !data.contains(code.as_str())
            && !data.contains(&deskpane_iroh::device_id(guest.id()))
    );
    assert!(f.rt.store.dir().join(crate::directory::DISABLED).exists());
    let store = f.rt.store.clone();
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
    let (id, port) = f.rt
        .codes()
        .endpoint
        .and_then(|ep| ep.location(std::net::Ipv4Addr::LOCALHOST.into()))
        .unwrap();
    f.addr = EndpointAddr::new(id).with_ip_addr(([127, 0, 0, 1], port).into());
    assert!(f.rt.codes().host.attempts().is_none());
    assert!(matches!(
        f.desktop(&guest, &visitor, false, false).await.1,
        MessageBody::Error(_)
    ));
    assert!(matches!(
        f.desktop(&owner, &saved, false, false).await.1,
        MessageBody::Welcome(_)
    ));
}

// Start disabled, restart against the test service and exercise the actual
// reporter task, CLI change path and lookup response before connecting.
async fn background_directory(port: u16, relay: deskpane_iroh::RelayUrl) {
    assert!(deskpane_iroh::loopback_only());
    let base = format!("http://127.0.0.1:{port}");
    let mut f = Fixture::new().await;
    let marker = f.rt.store.dir().join(crate::directory::DISABLED);
    assert!(marker.exists());
    drop(f._server);
    std::fs::write(
        f.rt.store.dir().join("iroh.json"),
        serde_json::json!({
            "relay_url":relay.to_string(),"directory_url":base
        })
        .to_string(),
    )
    .unwrap();
    f._server = IrohServer::start_with_options(f.rt.clone(), 0, false)
        .await
        .unwrap()
        .unwrap();
    let code = f.rt.create_code(Purpose::Temporary, false).await.unwrap();
    let number = timeout(Duration::from_secs(10), async {
        loop {
            // The live number is published before the snapshot is saved
            // and the disabled marker is removed.
            let number = f.rt.codes().number;
            if let Some(n) = number.filter(|_| !marker.try_exists().unwrap()) {
                break n;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap();
    let client = crate::directory::client().unwrap();
    let lookup = format!("{base}/v1/numbers/{}", number.digits());
    let data = client
        .get(&lookup)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .bytes()
        .await
        .unwrap();
    let record: serde_json::Value = serde_json::from_slice(&data).unwrap();
    let bytes = BASE64.decode(record["record"].as_str().unwrap()).unwrap();
    let (signed, sig) = bytes.split_at(bytes.len() - 64);
    assert_eq!(&signed[..23], b"deskpane-directory-v1\x00\x01");
    let id = EndpointId::from_bytes(signed[23..55].try_into().unwrap()).unwrap();
    id.verify(
        signed,
        &deskpane_iroh::iroh::Signature::from_bytes(sig.try_into().unwrap()),
    )
    .unwrap();
    let url = std::str::from_utf8(&signed[65..])
        .unwrap()
        .replacen("https://", "http://", 1);
    assert_eq!(url, relay.to_string());
    f.addr = EndpointAddr::new(id).with_relay_url(url.parse().unwrap());
    let ep = Endpoint::builder(presets::Minimal)
        .clear_ip_transports()
        .relay_mode(RelayMode::custom([relay]))
        .bind()
        .await
        .unwrap();
    let (attempt, grant) = f
        .exchange(
            &ep,
            &code,
            None,
            Some(Entry::Number(number.digits().into())),
        )
        .await;
    let saved = token(grant);
    assert!(f._server.change_number().await.starts_with("New number "));
    assert_ne!(f.rt.codes().number, Some(number));
    assert_eq!(client.get(lookup).send().await.unwrap().status(), 404);
    assert!(
        token(
            f.exchange(&ep, &code, Some((attempt, Purpose::Temporary)), None)
                .await
                .1
        ) == saved
    );

    let path = f.rt.store.dir().join(crate::directory::snapshot_name(
        id,
        &format!("{base}/v1/host").parse().unwrap(),
    ));
    let original = f.rt.codes().number.unwrap();
    let second_port: u16 = std::env::var("DESKPANE_SECOND_DIRECTORY_TEST_PORT")
        .unwrap()
        .parse()
        .unwrap();
    let second = format!("http://127.0.0.1:{second_port}");
    let switch = |base: &str| {
        std::fs::write(
            f.rt.store.dir().join("iroh.json"),
            serde_json::json!({
                "relay_url":url, "directory_url": base
            })
            .to_string(),
        )
        .unwrap();
    };
    drop(f._server);
    switch(&second);
    f._server = IrohServer::start_with_options(f.rt.clone(), 0, false)
        .await
        .unwrap()
        .unwrap();
    assert!(f.rt.codes().number.is_none());
    let _code = f.rt.create_code(Purpose::Temporary, false).await.unwrap();
    let other = timeout(Duration::from_secs(10), async {
        loop {
            if let Some(n) = f.rt.codes().number {
                break n;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap();
    assert!(client
        .get(format!("{second}/v1/numbers/{}", other.digits()))
        .send()
        .await
        .unwrap()
        .status()
        .is_success());
    assert_ne!(other, original);
    drop(f._server);
    switch(&base);

    // Force a weekly renewal in A. Reads still succeed while reports get 503.
    let mut snapshot: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    snapshot["due"] = 0.into();
    std::fs::write(&path, snapshot.to_string()).unwrap();
    let control = |data: serde_json::Value| {
        client
            .post(format!("{base}/control"))
            .body(data.to_string())
            .send()
    };
    control(serde_json::json!({"readOnly":true}))
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    f._server = IrohServer::start_with_options(f.rt.clone(), 0, false)
        .await
        .unwrap()
        .unwrap();
    timeout(Duration::from_secs(10), async {
        loop {
            let response = control(serde_json::json!({"refusals":true}))
                .await
                .unwrap()
                .bytes()
                .await
                .unwrap();
            if serde_json::from_slice::<serde_json::Value>(&response).unwrap()["count"]
                .as_u64()
                .unwrap_or_default()
                > 0
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap();
    for readonly in [true, false] {
        if !readonly {
            control(serde_json::json!({"readOnly":false,"now":now().unix_ms+120000}))
                .await
                .unwrap()
                .error_for_status()
                .unwrap();
            timeout(Duration::from_secs(20), async {
                while f.rt.codes().number_stale {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            })
            .await
            .unwrap();
        }
        assert_eq!(f.rt.codes().number, Some(original));
        assert_eq!(f.rt.codes().number_stale, readonly);
        assert!(client
            .get(format!("{base}/v1/numbers/{}", original.digits()))
            .send()
            .await
            .unwrap()
            .status()
            .is_success());
        let fresh = Endpoint::builder(presets::Minimal)
            .clear_ip_transports()
            .relay_mode(RelayMode::custom([url.parse().unwrap()]))
            .bind()
            .await
            .unwrap();
        let code = f.rt.create_code(Purpose::Temporary, false).await.unwrap();
        let _ = token(
            f.exchange(
                &fresh,
                &code,
                None,
                Some(Entry::Number(original.digits().into())),
            )
            .await
            .1,
        );
        fresh.close().await;
    }

    // Restart with the same saved mapping. The local Worker holds its clock
    // fixed, so the immediate PUT on re-enable gets a one-minute limit.

    let confirmed = std::fs::read(&path).unwrap();
    drop(f._server);
    f._server = IrohServer::start_with_options(f.rt.clone(), 0, true)
        .await
        .unwrap()
        .unwrap();
    assert!(marker.exists());
    assert!(f.rt.codes().number.is_none());
    tokio::time::sleep(Duration::from_millis(1100)).await;
    assert_eq!(std::fs::read(&path).unwrap(), confirmed);
    drop(f._server);
    f._server = IrohServer::start_with_options(f.rt.clone(), 0, false)
        .await
        .unwrap()
        .unwrap();
    timeout(Duration::from_secs(10), async {
        loop {
            let state: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
            if state["put_after"].as_u64().unwrap() > 0 {
                assert_eq!(state["confirmed"], false);
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap();
    assert!(marker.exists());
    assert_eq!(f.rt.codes().number, Some(original));
    assert!(f.rt.codes().number_stale);
}

#[tokio::test]
async fn quic_cancelled_takeovers_release_only_after_cleanup() {
    for cause in ["disconnect", "remove", "disable", "expire"] {
        let f = Fixture::new().await;
        let guest = endpoint().await;
        let owner = endpoint().await;
        let code = f.rt.create_code(Purpose::LongTerm, false).await.unwrap();
        let saved = token(f.exchange(&owner, &code, None, Some(f.pass())).await.1);
        let code = f.rt.create_code(Purpose::Temporary, false).await.unwrap();
        let visitor = token(f.exchange(&guest, &code, None, Some(f.pass())).await.1);
        let (_first, response) = f.desktop(&guest, &visitor, false, false).await;
        assert!(matches!(response, MessageBody::Welcome(_)));
        let old = f.rt.codes().live.as_ref().unwrap().0;
        let (release, wait) = tokio::sync::oneshot::channel();
        f.rt.codes().cleanup = Some(wait);
        {
            let takeover = f.desktop(&owner, &saved, true, false);
            tokio::pin!(takeover);
            assert!(timeout(Duration::from_millis(200), &mut takeover)
                .await
                .is_err());
            assert!(f.rt.codes().reservation.is_some());
            assert!(matches!(
                f.desktop(&guest, &visitor, false, false).await.1,
                MessageBody::Error(_)
            ));
            assert!(f.rt.create_code(Purpose::LongTerm, false).await.is_none());
            match cause {
                "remove" => {
                    assert!(f
                        .rt
                        .revoke_client(&deskpane_iroh::device_id(owner.id()))
                        .await
                        .unwrap());
                }
                "disable" => f.rt.set_control_enabled(false).await.unwrap(),
                "expire" => {}
                _ => owner.close().await,
            }
            if cause != "disconnect" {
                let (_, response) = timeout(Duration::from_secs(6), &mut takeover)
                    .await
                    .unwrap();
                assert!(matches!(response, MessageBody::Error(_)));
            }
        }
        timeout(Duration::from_secs(2), async {
            while f.rt.codes().reservation.is_some() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert!(f.rt.codes().host.cleaning());
        release.send(()).unwrap();
        timeout(Duration::from_secs(2), async {
            while f.rt.codes().live.is_some() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        if cause == "disable" {
            f.rt.set_control_enabled(true).await.unwrap();
        }
        let (_conn, result) = f.desktop(&guest, &visitor, false, false).await;
        if cause == "disable" {
            assert!(matches!(result, MessageBody::Error(_)));
        } else {
            assert!(matches!(result, MessageBody::Welcome(_)));
            let mut codes = f.rt.codes();
            let live = codes.live.as_ref().unwrap().0;
            codes.host.closed(now(), old);
            assert!(codes.host.accepts_input(live));
        }
    }
}

#[tokio::test]
async fn paired_cleanup_blocks_pairing_without_reporting_a_guest() {
    use crate::local::{LocalHost, Request};
    let f = Fixture::configured(None, true).await;
    let panel = LocalHost::new(f.rt.clone(), String::new(), None, || None);
    let owner = endpoint().await;
    let code = f.rt.create_code(Purpose::LongTerm, false).await.unwrap();
    let saved = token(f.exchange(&owner, &code, None, Some(f.pass())).await.1);
    let (conn, reply) = f.desktop(&owner, &saved, false, false).await;
    assert!(matches!(reply, MessageBody::Welcome(_)));

    let (release, wait) = tokio::sync::oneshot::channel();
    f.rt.codes().cleanup = Some(wait);
    conn.close(0u32.into(), b"");
    timeout(Duration::from_secs(5), async {
        while !f.rt.codes().host.cleaning() {
            tokio::task::yield_now().await;
        }
        assert!(!f.rt.codes().host.guest_open());
        let reply = panel.apply(Request::Generate {}).await.unwrap();
        assert!(reply.code.is_none());
        assert_eq!(reply.generation_error(), Some(deskpane_i18n::desktop_cleaning()));
        assert_eq!(
            f.rt.try_create_code(Purpose::LongTerm, false).await.err(),
            reply.generation_error()
        );
        release.send(()).unwrap();
        while f.rt.codes().host.cleaning() {
            tokio::task::yield_now().await;
        }
        assert!(f.rt.create_code(Purpose::LongTerm, false).await.is_some());
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn managed_guest_blocks_pipe_and_console() {
    use crate::local::{LocalHost, Request};
    let f = Fixture::configured(None, true).await;
    let panel = LocalHost::new(f.rt.clone(), String::new(), None, || None);
    let guest = endpoint().await;
    let code = f.rt.create_code(Purpose::Temporary, false).await.unwrap();
    let visitor = token(f.exchange(&guest, &code, None, Some(f.pass())).await.1);
    assert!(panel
        .apply(Request::Generate {})
        .await
        .unwrap()
        .code
        .is_some());
    let (_conn, response) = f.desktop(&guest, &visitor, false, false).await;
    assert!(matches!(response, MessageBody::Welcome(_)));
    assert!(panel
        .apply(Request::CodeStatus {})
        .await
        .unwrap()
        .code
        .is_none());
    let reply = panel.apply(Request::Generate {}).await.unwrap();
    assert!(reply.code.is_none());
    let rejected = panel.apply(Request::CreateCode { purpose: crate::local::Use::Pair, audio: false }).await.unwrap();
    assert_eq!(rejected.input_error.as_deref(), Some("deskpane:pair_guest_active"));
    assert_eq!(rejected.generation_error(), Some(deskpane_i18n::pair_guest_active()));
    let view = panel.apply(Request::AccessStatus {}).await.unwrap().access.unwrap();
    assert_eq!(view.blocked, Some(crate::local::Block::Guest));
    assert!(view.visitors.iter().any(|v| v.connected));
    assert_eq!(
        reply.generation_error(),
        Some(deskpane_i18n::pair_guest_active())
    );
    let reason = panel
        .apply_request(Request::Generate {}, false)
        .await
        .err()
        .unwrap();
    assert_eq!(reason.to_string(), deskpane_i18n::pair_guest_active());
    assert_eq!(
        f.rt.try_create_code(Purpose::LongTerm, false).await.err(),
        reply.generation_error()
    );
    f.rt.end_session(Some(&deskpane_iroh::device_id(guest.id())))
        .await;
    assert!(matches!(
        f.desktop(&guest, &visitor, false, false).await.1,
        MessageBody::Error(_)
    ));
}

#[tokio::test]
#[allow(deprecated)]
async fn tls_locate_to_quic_and_outside_budget() {
    let mut f = Fixture::new().await;
    let identity = f.rt.store.load_or_generate_tls("localhost").unwrap();
    let tls = crate::server::start_tls_server("127.0.0.1:0", &identity, f.rt.clone())
        .await
        .unwrap();
    let mut roots = rustls::RootCertStore::empty();
    roots.add(identity.cert_der.into()).unwrap();
    let config = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_root_certificates(roots)
    .with_no_client_auth();
    let tcp = tokio::net::TcpStream::connect(tls.local_addr)
        .await
        .unwrap();
    let mut stream = tokio_rustls::TlsConnector::from(Arc::new(config))
        .connect("localhost".try_into().unwrap(), tcp)
        .await
        .unwrap();
    write_json(
        &mut stream,
        serde_json::json!({"version":1,"type":"locate","payload":{}}),
    )
    .await
    .unwrap();
    let n = stream.read_u32().await.unwrap();
    assert!(n < 1024);
    let mut data = vec![0; n as usize];
    stream.read_exact(&mut data).await.unwrap();
    let answer: serde_json::Value = serde_json::from_slice(&data).unwrap();
    let loc = &answer["payload"];
    let port = loc["port"].as_u64().unwrap() as u16;
    assert!(f._server.bound_sockets().iter().any(|a| a.is_ipv4() && a.port() == port));
    f.addr = EndpointAddr::new(loc["key"].as_str().unwrap().parse().unwrap())
        .with_ip_addr((tls.local_addr.ip(), port).into());
    let pass = || {
        Entry::Pass(Bytes(
            BASE64
                .decode(loc["pass"].as_str().unwrap())
                .unwrap()
                .try_into()
                .unwrap(),
        ))
    };
    let code = f.rt.create_code(Purpose::Temporary, false).await.unwrap();
    let ep = endpoint().await;
    let _visitor = token(f.exchange(&ep, &code, None, Some(pass())).await.1);
    let other = endpoint().await;
    let code = f.rt.create_code(Purpose::Temporary, false).await.unwrap();
    for entry in [Some(pass()), None] {
        assert!(matches!(
            f.exchange(&other, &code, None, entry).await.1,
            Message::CodeError {
                reason: Reason::Refused
            }
        ));
    }
    assert_eq!(f.rt.codes().host.attempts(), Some((0, 0)));
    for i in 1..=5 {
        let (conn, _tx, _rx, _proof) = start_exchange(&f, &other, &code).await;
        conn.close(0u32.into(), b"");
        assert_eq!(f.rt.codes().host.attempts(), Some((i, i)));
    }
    tls.shutdown().await;
}

#[tokio::test]
async fn lost_commit_reconciles_exact_record_or_removes_it() {
    for committed in [false, true] {
        let f = Fixture::new().await;
        let device = deskpane_iroh::SecretKey::generate();
        let id = deskpane_iroh::device_id(device.public());
        let mut old = None;
        for round in 0..2 {
            let code = f.rt.create_code(Purpose::LongTerm, false).await.unwrap();
            let ep = endpoint().await;
            let (_conn, mut tx, mut rx, verified) = start_exchange(&f, &ep, &code).await;
            if round == 1 {
                f.rt.saves
                    .lose_result
                    .store(true, std::sync::atomic::Ordering::Relaxed);
                if !committed {
                    f.rt.store.fail_next_write();
                }
            }
            write(
                &mut tx,
                verified
                    .finish("App".into(), Kind::App, Some(&device))
                    .unwrap(),
            )
            .await
            .ok()
            .unwrap();
            let result = read(&mut rx).await.ok().unwrap();
            if round == 0 {
                let _token = token(result);
                old = Some(f.rt.store.read_current().unwrap().paired_clients.remove(0));
            } else {
                assert!(matches!(
                    result,
                    Message::CodeError {
                        reason: Reason::Refused
                    }
                ));
            }
        }
        timeout(Duration::from_secs(5), async {
            while f.rt.codes().checking.contains(device.public().as_bytes()) {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        let disk = f.rt.store.read_current().unwrap();
        let expected = if committed { None } else { old.as_ref() };
        assert!(disk.paired_clients.first() == expected);
        assert!(f.rt.state.lock().await.paired_clients.first() == expected);
        assert_eq!(f.rt.codes().host.is_paired(key(&id)), !committed);
    }
}

#[tokio::test]
async fn browser_scope_and_host_diagnostics() {
    use deskpane_protocol::SessionRequest;
    let log = tempfile::tempfile().unwrap();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(log.try_clone().unwrap())
        .with_env_filter("deskpane_host=trace,deskpane_code=trace,deskpane_host_core=trace")
        .finish();
    let _capture = tracing::subscriber::set_default(subscriber);
    tracing::info!("diagnostic capture started");
    let f = Fixture::new().await;
    let ep = endpoint().await;
    let code = f.rt.create_code(Purpose::LongTerm, false).await.unwrap();
    let pass = f.rt.codes().host.issue_pass(now()).unwrap();
    let (attempt, result) = f
        .exchange(&ep, &code, None, Some(Entry::Pass(Bytes(pass))))
        .await;
    let token = token(result);
    let saved = f.rt.store.read_current().unwrap().paired_clients.remove(0);
    assert_eq!(display_name(&saved, std::slice::from_ref(&saved)), saved.client_name);
    let mut other = saved.clone();
    other.client_id = "other".into();
    assert!(display_name(&saved, &[other]).ends_with(&ep.id().to_string()[..8]));
    assert!(
        !saved.gamepad_enabled
            && !saved.clipboard_enabled
            && !saved.terminal_enabled
            && !saved.file_transfer_enabled
    );
    for session in [
        SessionRequest::Snapshot,
        SessionRequest::CheckSnapshot,
        SessionRequest::Terminal {
            cols: 80,
            rows: 24,
            resume: None,
        },
        SessionRequest::FileTransfer { root_hint: None },
        SessionRequest::ClipboardImage {
            update_id: uuid::Uuid::new_v4().to_string(),
            direction: deskpane_protocol::ClipboardImageDirection::Upload,
        },
    ] {
        let conn = ep
            .connect(f.addr.clone(), deskpane_iroh::ALPN)
            .await
            .unwrap();
        let (mut tx, mut rx) = conn.open_bi().await.unwrap();
        write_message(
            &mut tx,
            &WireMessage::v1(MessageBody::Hello(Hello {
                client_id: deskpane_iroh::device_id(ep.id()),
                client_name: "Browser".into(),
                auth_token: token.clone(),
                capabilities: Capabilities::default(),
                session: Some(session),
            })),
        )
        .await
        .unwrap();
        assert!(matches!(
            read_message(&mut rx).await.unwrap().unwrap().body,
            MessageBody::Error(_)
        ));
    }
    let mut log = log;
    std::io::Seek::rewind(&mut log).unwrap();
    let mut text = String::new();
    std::io::Read::read_to_string(&mut log, &mut text).unwrap();
    assert!(text.contains("diagnostic capture started"));
    for secret in [
        token,
        BASE64.encode(attempt),
        BASE64.encode(pass),
        code.to_string(),
        code.replace('-', ""),
        "code_start".into(),
        "code_reply".into(),
        "code_finish".into(),
        "code_result".into(),
    ] {
        assert!(!text.contains(&secret));
    }
}

#[tokio::test]
async fn console_ends_only_named_guest() {
    let f = Fixture::new().await;
    let first = endpoint().await;
    let second = endpoint().await;
    for guest in [&first, &second] {
        let code = f.rt.create_code(Purpose::Temporary, false).await.unwrap();
        let _visitor = token(f.exchange(guest, &code, None, Some(f.pass())).await.1);
    }
    let one = deskpane_iroh::device_id(first.id());
    let two = deskpane_iroh::device_id(second.id());
    let command = format!("guest-end {}", serde_json::to_string(&one).unwrap());
    f.rt.end_session(Some(&crate::cli::revoke_id(&command).unwrap()))
        .await;
    assert!(f.rt.codes().host.guest(*first.id().as_bytes()).is_none());
    assert!(f.rt.codes().host.guest(*second.id().as_bytes()).is_some());
    let command = format!("guest-end {two}");
    f.rt.end_session(Some(&crate::cli::revoke_id(&command).unwrap()))
        .await;
    assert!(f.rt.state.lock().await.temporary.is_empty());
}

#[tokio::test]
async fn quic_racing_devices_and_guest_reconnect() {
    timeout(Duration::from_secs(25), async {
        let f = Fixture::new().await;
        let a = endpoint().await;
        let b = endpoint().await;
        let g = endpoint().await;
        let grant = async |ep: &Endpoint, purpose| {
            let code = f.rt.create_code(purpose, false).await.unwrap();
            token(f.exchange(ep, &code, None, Some(f.pass())).await.1)
        };
        let ta = grant(&a, Purpose::LongTerm).await;
        let tb = grant(&b, Purpose::LongTerm).await;
        let tg = grant(&g, Purpose::Temporary).await;
        let wait_idle = async || {
            while f.rt.active_session_client_id.lock().await.is_some() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        let (visit, response) = f.desktop(&g, &tg, false, false).await;
        assert!(matches!(response, MessageBody::Welcome(_)));
        let (release, wait) = tokio::sync::oneshot::channel();
        f.rt.codes().cleanup = Some(wait);
        let competing = async {
            while f.rt.codes().reservation.is_none() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            assert!(matches!(
                f.desktop(&g, &tg, false, false).await.1,
                MessageBody::Error(_)
            ));
            release.send(()).unwrap();
        };
        let ((ca, ra), (cb, rb), ()) = tokio::join!(
            f.desktop(&a, &ta, true, false),
            f.desktop(&b, &tb, true, false),
            competing
        );
        let (holder, other, credential) = match (ra, rb) {
            (MessageBody::Welcome(_), MessageBody::Error(_)) => (ca, &b, &tb),
            (MessageBody::Error(_), MessageBody::Welcome(_)) => (cb, &a, &ta),
            _ => panic!("expected a single owner"),
        };
        drop(visit);
        for _ in 0..3 {
            assert!(matches!(
                f.desktop(&g, &tg, false, false).await.1,
                MessageBody::Error(_)
            ));
        }
        assert!(matches!(
            f.desktop(other, credential, true, false).await.1,
            MessageBody::Error(_)
        ));
        holder.close(0u32.into(), b"");
        wait_idle().await;
        let (visit, response) = f.desktop(&g, &tg, false, false).await;
        assert!(matches!(response, MessageBody::Welcome(_)));
        assert!(matches!(
            f.desktop(other, credential, true, true).await.1,
            MessageBody::Error(_)
        ));
        visit.close(0u32.into(), b"");
        wait_idle().await;
        let (opened, response) = f.desktop(other, credential, true, false).await;
        assert!(matches!(response, MessageBody::Welcome(_)));
        opened.close(0u32.into(), b"");
        wait_idle().await;
        let ((_guest, r1), (_owner, r2)) = tokio::join!(
            f.desktop(&g, &tg, false, false),
            f.desktop(&a, &ta, false, false)
        );
        assert!(matches!(
            (r1, r2),
            (MessageBody::Error(_), MessageBody::Welcome(_))
                | (MessageBody::Welcome(_), MessageBody::Error(_))
        ));
    })
    .await
    .unwrap();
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
async fn control_on_restores_input_for_a_paired_viewer() {
    let f = Fixture::new().await;
    let ep = endpoint().await;
    let code = f.rt.create_code(Purpose::LongTerm, false).await.unwrap();
    // App input can use the control stream without a browser video epoch.
    let fresh = endpoint().await;
    let (_pair, mut tx, mut rx, verified) = start_exchange(&f, &fresh, &code).await;
    let finish = verified
        .finish("App".into(), Kind::App, Some(ep.secret_key()))
        .unwrap();
    write(&mut tx, finish).await.ok().unwrap();
    let saved = token(read(&mut rx).await.ok().unwrap());
    f.rt.set_control_enabled(false).await.unwrap();
    let (_conn, mut tx, mut rx, reply) = f.desktop_stream(&ep, &saved, false, false).await;
    assert!(matches!(reply, MessageBody::Welcome(w) if !w.control_enabled));

    timeout(Duration::from_secs(5), async {
        for seq in [1, 2] {
            if seq == 2 {
                f.rt.set_control_enabled(true).await.unwrap();
                loop {
                    let msg = read_message(&mut rx).await.unwrap().unwrap();
                    if let MessageBody::ControlState(state) = msg.body {
                        assert!(state.active);
                        break;
                    }
                }
            }
            let input = InputEventMessage::display(
                seq,
                InputEvent::Key {
                    key: KeyCode::KeyA,
                    pressed: true,
                    repeat: false,
                },
            );
            // The pong confirms the host processed the preceding input on this stream.
            let ping = deskpane_protocol::Ping { seq, sent_at_ms: 0 };
            for body in [MessageBody::InputEvent(input), MessageBody::Ping(ping)] {
                write_message(&mut tx, &WireMessage::v1(body)).await.unwrap();
            }
            loop {
                let msg = read_message(&mut rx).await.unwrap().unwrap();
                if matches!(msg.body, MessageBody::Pong(p) if p.seq == seq) {
                    break;
                }
            }
            if seq == 1 {
                assert!(f.desktop.recorded_inputs().is_empty());
            }
        }
        assert!(matches!(
            f.desktop.recorded_inputs()[..],
            [crate::desktop::mock::RecordedInput::Key {
                key: KeyCode::KeyA,
                pressed: true,
                ..
            }]
        ));
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn full_discovery_queue_only_blocks_unverified_paths() {
    let f = Fixture::new().await;
    let code = f.rt.create_code(Purpose::Temporary, false).await.unwrap();
    let peer = deskpane_iroh::SecretKey::generate().public();
    let context = || Connection::new(f.addr.id, peer, Bytes([1; 32]));
    let (_, start) = Client::start(context(), Code::parse(&code).unwrap(), None).unwrap();
    let request = Request::parse(context(), start).unwrap();
    let waiters = tokio::sync::Semaphore::new(8);
    // A successful wait alone cannot authorize a path that changed again.
    let found = async { Ok((std::net::Ipv4Addr::LOCALHOST, 1).into()) };
    let attempt = begin_exchange(&f.rt, &request, &waiters, || false, found).await;
    assert!(matches!(attempt, Err(Reason::Refused)));
    assert_eq!(f.rt.codes().host.attempts(), Some((0, 0)));

    let _full = waiters.try_acquire_many(8).unwrap();
    let no_wait = || async { panic!("a full queue must never start a wait") };
    let attempt = begin_exchange(&f.rt, &request, &waiters, || false, no_wait()).await;
    assert!(matches!(attempt, Err(Reason::Busy)));
    assert_eq!(f.rt.codes().host.attempts(), Some((0, 0)));

    let attempt = begin_exchange(&f.rt, &request, &waiters, || true, no_wait()).await;
    assert!(attempt.is_ok());
    assert_eq!(f.rt.codes().host.attempts(), Some((1, 0)));
}

#[tokio::test]
async fn non_lan_discovery_returns_without_charging() {
    let f = Fixture::new().await;
    let ep = endpoint().await;
    let code = f.rt.create_code(Purpose::Temporary, false).await.unwrap();
    let before = f.rt.codes().host.attempts();
    let start = std::time::Instant::now();
    let (_, result) = timeout(Duration::from_secs(7), f.exchange(&ep, &code, None, None))
        .await
        .unwrap();
    assert!(matches!(result, Message::CodeError { .. }));
    assert_eq!(before, f.rt.codes().host.attempts());
    assert!(start.elapsed() < Duration::from_secs(4));
}

#[tokio::test]
async fn review_unknown_hello_skips_disk() {
    let f = Fixture::new().await;
    let ep = endpoint().await;
    let stall = f.rt.store.stall_next_save();
    let rt = f.rt.clone();
    let writer = tokio::spawn(async move { rt.select_display("DISPLAY2").await });
    let release = stall.await.unwrap();
    let result = timeout(
        Duration::from_secs(2),
        f.desktop(&ep, "unknown", false, false),
    )
    .await;
    release.send(()).unwrap();
    writer.await.unwrap().unwrap();
    assert!(matches!(result, Ok((_, MessageBody::Error(_)))));
}

#[tokio::test]
async fn review_rejection_hides_host() {
    let f = Fixture::new().await;
    let ep = endpoint().await;
    for pairing_code in [
        "123456".to_owned(),
        deskpane_protocol::session_key::Secret::new([7; 16]).redeem_code(),
    ] {
        let conn = ep
            .connect(f.addr.clone(), deskpane_iroh::ALPN)
            .await
            .unwrap();
        let (mut tx, mut rx) = conn.open_bi().await.unwrap();
        let req = deskpane_protocol::PairRequest {
            client_id: deskpane_iroh::device_id(ep.id()),
            client_name: "Peer".into(),
            pairing_code,
        };
        deskpane_protocol::write_message(&mut tx, &WireMessage::v1(MessageBody::PairRequest(req)))
            .await
            .unwrap();
        let MessageBody::PairResponse(r) = deskpane_protocol::read_message(&mut rx)
            .await
            .unwrap()
            .unwrap()
            .body
        else {
            panic!()
        };
        assert!(!r.approved && r.host_id.is_empty() && r.host_name.is_empty());
    }
}

#[tokio::test]
async fn review_undelivered_approval_leaves_no_pairing() {
    let f = Fixture::new().await;
    let id = deskpane_iroh::device_id(deskpane_iroh::SecretKey::generate().public());
    let c = client(
        id.clone(),
        "Peer".into(),
        &Token(Zeroizing::new([7; 32])),
        Kind::App,
    );
    let grant = f.rt.saves.register(
        Withdrawal::Pairing(Credential {
            client_id: id.clone(),
            auth_token: c.auth_token.clone(),
        }),
        None,
    );
    let (ready, handoff) = tokio::sync::oneshot::channel();
    drop(handoff);
    let _ =
        f.rt.pair(
            c,
            Some(crate::policy::Nearby {
                check: Arc::new(|| true),
                ready,
            }),
            grant,
        )
        .await;
    assert!(!f.rt.codes().host.is_paired(key(&id)));
}

#[tokio::test]
async fn review_stalled_cleanup_is_visible() {
    let f = Fixture::new().await;
    let ep = endpoint().await;
    let code = f.rt.create_code(Purpose::Temporary, false).await.unwrap();
    let visit = token(f.exchange(&ep, &code, None, Some(f.pass())).await.1);
    let (_conn, reply) = f.desktop(&ep, &visit, false, false).await;
    assert!(matches!(reply, MessageBody::Welcome(_)));
    let (release, wait) = tokio::sync::oneshot::channel();
    f.rt.codes().cleanup = Some(wait);
    f.rt.end_session(Some(&deskpane_iroh::device_id(ep.id())))
        .await;
    timeout(Duration::from_secs(3), async {
        loop {
            if let Some(started) = f.rt.codes().cleanup_started.as_mut() {
                *started -= Duration::from_secs(17);
                break;
            }
            tokio::task::yield_now().await;
        }
    }).await.unwrap();
    let status = serde_json::to_value(f.rt.status().await).unwrap();
    assert_eq!(status["desktop_restart_required"], true);
    assert_eq!(
        f.rt.try_create_code(Purpose::LongTerm, false).await.err(),
        Some(deskpane_i18n::desktop_cleanup_stalled())
    );
    release.send(()).unwrap();
    timeout(Duration::from_secs(3), async {
        while f.rt.active_session_client_id.lock().await.is_some() {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap();
    let status = serde_json::to_value(f.rt.status().await).unwrap();
    assert_eq!(status["desktop_restart_required"], false);
}

#[tokio::test]
async fn mixed_guests_show_active_visit_and_end_all() {
    use crate::local::{LocalHost, Request};
    let f = Fixture::configured(None, true).await;
    let panel = LocalHost::new(f.rt.clone(), String::new(), None, || None);
    let first = endpoint().await;
    let second = endpoint().await;
    let code = f.rt.create_code(Purpose::Temporary, false).await.unwrap();
    let _visit = token(f.exchange(&first, &code, None, Some(f.pass())).await.1);
    let secret = f.rt.offer_session().await.unwrap();
    let active =
        f.rt.redeem_session(&deskpane_iroh::device_id(second.id()), "Active", &secret)
            .await
            .unwrap()
            .auth_token
            .unwrap();
    let (_conn, reply) = f.desktop(&second, &active, false, false).await;
    assert!(matches!(reply, MessageBody::Welcome(_)));
    let status = panel.apply(Request::SessionStatus {}).await.unwrap();
    assert!(status
        .temporary
        .unwrap()
        .visitor
        .unwrap()
        .ends_with("Active"));
    assert_eq!(f.rt.state.lock().await.temporary.len(), 2);
    panel.apply(Request::EndSession {}).await.unwrap();
    assert!(f.rt.state.lock().await.temporary.is_empty());
    assert!(f.rt.codes().guests.is_empty());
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
        f.rt.codes().number = Some(old);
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
                let current = f.rt.codes().number;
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
                let current = f.rt.codes().number;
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

#[tokio::test]
async fn paired_browser_has_desktop_media_but_cannot_enable_app_services_or_update() {
    use deskpane_protocol::{HostUpdate, HostUpdateStatus, UpdateFailure};
    let f = Fixture::new().await;
    let ep = endpoint().await;
    let code = f.rt.create_code(Purpose::LongTerm, false).await.unwrap();
    let auth = token(f.exchange(&ep, &code, None, Some(f.pass())).await.1);
    let id = deskpane_iroh::device_id(ep.id());
    assert!(!f.rt.set_terminal_enabled(&id, true).await.unwrap());
    assert!(!f.rt.set_file_transfer_enabled(&id, true).await.unwrap());
    assert!(!f.rt.set_gamepad_enabled(&id, true).await.unwrap());
    assert!(!f.rt.set_clipboard_enabled(&id, &auth, true).await.unwrap());

    let conn = ep
        .connect(f.addr.clone(), deskpane_iroh::ALPN_V2)
        .await
        .unwrap();
    let (mut tx, mut rx) = conn.open_bi().await.unwrap();
    let caps = Capabilities {
        host_update: Some(String::new()),
        host_update_commit: true,
        control_state: true,
        gamepad: true,
        virtual_display: true,
        clipboard_text: true,
        file_clipboard: true,
        video_stream: true,
        video_visibility: true,
        desktop_input: true,
        webrtc_lan: true,
        ..Default::default()
    };
    write_message(
        &mut tx,
        &WireMessage::v1(MessageBody::Hello(Hello {
            client_id: id.clone(),
            client_name: "App".into(),
            auth_token: auth.clone(),
            capabilities: caps,
            session: None,
        })),
    )
    .await
    .unwrap();
    let MessageBody::Welcome(w) = read_message(&mut rx).await.unwrap().unwrap().body else {
        panic!("no welcome")
    };
    let caps = w.capabilities;
    assert!(caps.video_stream && caps.webrtc_lan);
    assert!(!caps.gamepad && !caps.virtual_display && !caps.clipboard_text && !caps.file_clipboard);
    assert!(caps.host_update.is_none() && !caps.host_update_commit);
    for action in [HostUpdate::Check, HostUpdate::Install] {
        write_message(&mut tx, &WireMessage::v1(MessageBody::HostUpdate(action)))
            .await
            .unwrap();
        timeout(Duration::from_secs(3), async {
            loop {
                if let MessageBody::HostUpdateStatus(status) =
                    read_message(&mut rx).await.unwrap().unwrap().body
                {
                    assert!(matches!(
                        status,
                        HostUpdateStatus::Failed {
                            reason: UpdateFailure::Control
                        }
                    ));
                    break;
                }
            }
        })
        .await
        .unwrap();
    }
    assert!(f.rt.revoke_client(&id).await.unwrap());
    timeout(Duration::from_secs(3), async {
        while matches!(read_message(&mut rx).await, Ok(Some(_))) {}
    })
    .await
    .unwrap();
    assert!(matches!(
        f.desktop(&ep, &auth, false, false).await.1,
        MessageBody::Error(_)
    ));
}

#[tokio::test]
async fn rollback_cannot_promote_a_browser_and_only_its_owner_can_unpair() {
    let f = Fixture::new().await;
    let browser = endpoint().await;
    let app = endpoint().await;
    let code = f.rt.create_code(Purpose::LongTerm, false).await.unwrap();
    let auth = token(f.exchange(&browser, &code, None, Some(f.pass())).await.1);
    let code = f.rt.create_code(Purpose::LongTerm, false).await.unwrap();
    let fresh = endpoint().await;
    let (_pair, mut tx, mut rx, verified) = start_exchange(&f, &fresh, &code).await;
    let finish = verified
        .finish("App".into(), Kind::App, Some(app.secret_key()))
        .unwrap();
    write(&mut tx, finish).await.ok().unwrap();
    let other = token(read(&mut rx).await.ok().unwrap());
    let disk = std::fs::read(f._dir.path().join("host_state.json")).unwrap();
    // The old schema skips unknown fields. Even an old trust migration
    // granting every app full rights never receives the browser token.
    let legacy: crate::config::HostState = serde_json::from_slice(&disk).unwrap();
    assert_eq!(legacy.paired_clients.len(), 1);
    assert!(legacy.paired_clients[0].auth_token == other);
    let devices = crate::local::saved_devices(f._dir.path()).unwrap();
    assert_eq!(devices.len(), 2);
    let snapshot = crate::local::Snapshot {
        devices,
        clipboard_allowed: true,
        ..Default::default()
    };
    assert!(!snapshot.withholds());
    assert!(snapshot
        .devices
        .iter()
        .any(|d| d.name.starts_with("Browser ") && !d.terminal && !d.file_transfer));
    let remove = async |ep: &Endpoint, secret: &str| {
        let conn = ep
            .connect(f.addr.clone(), deskpane_iroh::ALPN_V2)
            .await
            .unwrap();
        let (mut tx, mut rx) = conn.open_bi().await.unwrap();
        write_json(
            &mut tx,
            serde_json::json!({
                "version":1,"type":"unpair_browser","payload":{"auth_token":secret}
            }),
        )
        .await
        .unwrap();
        let Ok(n) = rx.read_u32().await else {
            return false;
        };
        assert!(n < 512);
        let mut bytes = vec![0; n as usize];
        rx.read_exact(&mut bytes).await.unwrap();
        serde_json::from_slice::<serde_json::Value>(&bytes).unwrap()["type"] == "browser_unpaired"
    };
    assert!(!remove(&app, &auth).await);
    assert!(!remove(&app, &other).await);
    assert!(!remove(&browser, &other).await);
    assert_eq!(f.rt.store.read_current().unwrap().paired_clients.len(), 2);
    assert!(remove(&browser, &auth).await);
    let left = f.rt.store.read_current().unwrap().paired_clients;
    assert_eq!(left.len(), 1);
    assert!(left[0].auth_token == other);
    assert!(matches!(
        f.desktop(&browser, &auth, false, false).await.1,
        MessageBody::Error(_)
    ));
}

#[tokio::test]
async fn panel_withdrawal_before_rename_leaves_no_pairing_on_disk() {
    use crate::local::{LocalHost, OfferStatus, Request, Use};
    let f = Fixture::configured(None, true).await;
    let panel = LocalHost::new(f.rt.clone(), String::new(), None, || None);
    let ep = endpoint().await;
    let offer = panel.apply(Use::Pair.request(false)).await.unwrap();
    let expected = offer.offer_id().unwrap();
    let code = offer.code.unwrap();
    let started = f.rt.store.stall_next_save();
    let save = f.exchange(&ep, &code, None, Some(f.pass()));
    let revoke = async {
        let release = started.await.unwrap();
        let pending = panel.apply(Request::VoidCode { expected }).await.unwrap();
        assert_eq!(pending.access.unwrap().status, OfferStatus::Withdrawing);
        assert!(f.rt.store.read_state().unwrap().paired_clients.is_empty());
        release.send(()).unwrap();
    };
    let ((_, result), _) = tokio::join!(save, revoke);
    assert!(matches!(result, Message::CodeError { .. }));
    let done = panel.apply(Request::AccessStatus {}).await.unwrap();
    assert_eq!(done.access.unwrap().status, OfferStatus::Withdrawn);
    assert!(f.rt.store.load_state().unwrap().paired_clients.is_empty());
    assert!(f.rt.state.lock().await.paired_clients.is_empty());
}

#[tokio::test]
async fn panel_withdrawal_waits_for_durable_rollback_and_retries_a_failed_write() {
    use crate::local::{LocalHost, OfferStatus, Request, Use};
    let f = Fixture::configured(None, true).await;
    let panel = LocalHost::new(f.rt.clone(), String::new(), None, || None);
    let ep = endpoint().await;
    let offer = panel.apply(Use::Pair.request(false)).await.unwrap();
    let code = offer.code.unwrap();
    let expected = offer.access.unwrap().offer_id();
    f.rt.codes().change = crate::local::NumberChange::Changed;
    let generation = expected.generation;
    let cancel = || panel.apply(Request::VoidCode { expected });
    let (tx, started) = tokio::sync::oneshot::channel();
    *f.rt.saves.committed.lock().unwrap() = Some(tx);
    let save = f.exchange(&ep, &code, None, Some(f.pass()));
    let revoke = async {
        let release = started.await.unwrap();
        let pending = cancel().await.unwrap();
        let receipt = pending.access.unwrap();
        assert_eq!(receipt.status, OfferStatus::Withdrawing);
        assert_eq!(receipt.tray_notice().as_deref(), Some(deskpane_i18n::offer_saving()));
        for purpose in [Use::Temporary, Use::Pair, Use::Legacy] {
            let denied = panel.apply(Request::ReplaceCode { purpose, expected, audio: false }).await.unwrap();
            assert_eq!(denied.generation_error(), Some(deskpane_i18n::offer_pending()));
            assert_eq!(denied.offer_id(), Some(expected));
        }
        assert!(panel.apply(Request::Generate {}).await.is_err());
        assert!(pending.code.is_none());
        f.rt.codes().fail_rollback = true;
        release.send(()).unwrap();
    };
    let ((_, result), _) = tokio::join!(save, revoke);
    assert!(matches!(result, Message::CodeError { .. }));
    let failed = panel.apply(Request::AccessStatus {}).await.unwrap();
    assert_eq!(failed.access.as_ref().unwrap().status, OfferStatus::RemovalFailed);
    assert_eq!(failed.access.as_ref().unwrap().tray_notice().as_deref(), Some(deskpane_i18n::offer_retry()));
    assert!(panel.apply(Request::Generate {}).await.is_err());
    let refused = panel.apply(Request::ReplaceCode { purpose: Use::Legacy, expected, audio: false }).await.unwrap();
    assert_eq!(refused.generation_error(), Some(deskpane_i18n::offer_retry()));
    for purpose in [Use::Temporary, Use::Pair, Use::Legacy] {
        assert!(!failed.allows_code(purpose));
        let _ = panel.apply(purpose.request(false)).await;
        let retained = panel.apply(Request::AccessStatus {}).await.unwrap().access.unwrap();
        assert_eq!(retained.status, OfferStatus::RemovalFailed);
        assert_eq!(retained.generation, generation);
    }
    assert_eq!(f.rt.store.load_state().unwrap().paired_clients.len(), 1);
    assert!(f.rt.state.lock().await.paired_clients.is_empty());
    assert_eq!(cancel().await.unwrap().access.unwrap().status, OfferStatus::Withdrawn);
    assert!(panel.apply(Request::Generate {}).await.unwrap().code.is_some());
    assert!(f.rt.store.load_state().unwrap().paired_clients.is_empty());
}

#[tokio::test]
async fn stale_panel_cannot_invalidate_a_replacement_of_any_purpose() {
    use crate::local::{LocalHost, OfferStatus, Request, Use};
    let f = Fixture::configured(None, true).await;
    let panel = LocalHost::new(f.rt.clone(), String::new(), None, || None);
    for purpose in [Use::Temporary, Use::Pair, Use::Legacy] {
        let previous = panel.apply(Use::Temporary.request(false)).await.unwrap();
        let expected = previous.offer_id().unwrap();
        let generation = expected.generation;
        let replacement = panel.apply(purpose.request(false)).await.unwrap().code.unwrap();
        let current = panel.apply(Request::VoidCode { expected }).await.unwrap();
        let access = current.access.unwrap();
        assert_eq!(access.purpose, purpose);
        assert_ne!(access.generation, generation);
        assert_eq!(access.status, OfferStatus::Open);
        let after = panel.apply(Request::PrivateStatus {}).await.unwrap();
        assert!(after.code.as_ref() == Some(&replacement));
        let void = panel.apply(Request::VoidCode { expected: access.offer_id() }).await.unwrap();
        assert_eq!(void.access.unwrap().status, OfferStatus::Withdrawn);
    }
}
