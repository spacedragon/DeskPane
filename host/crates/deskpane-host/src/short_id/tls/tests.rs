use super::*;
use crate::{
    config::HostStore,
    desktop::mock::MockDesktopBackend,
    server::{start_tls_server, RunningHostServer},
    short_id::{key, write_json},
};
use deskpane_code::{Client, Code, Purpose, Verified};
use deskpane_iroh::SecretKey;
use deskpane_protocol::{
    code::{Entry, Kind},
    Capabilities, Hello, MessageBody, WireMessage,
};
use serde_json::{json, Value};
use tokio::io::AsyncReadExt;
use tokio_rustls::client::TlsStream as ClientStream;

/// A Host without QUIC. Its loopback address never counts as the LAN.
struct Desk {
    _dir: tempfile::TempDir,
    rt: Arc<HostRuntime>,
    server: RunningHostServer,
    roots: Arc<rustls::RootCertStore>,
    certificate: [u8; 32],
}

/// One connection that has asked for the location.
struct Wire {
    stream: ClientStream<TcpStream>,
    certificate: [u8; 32],
    location: Value,
}

struct Started {
    wire: Wire,
    verified: Verified,
}

impl Desk {
    async fn new() -> Self {
        Self::with_gate(false).await
    }
    async fn with_gate(managed: bool) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let store = HostStore::new(dir.path()).unwrap();
        let state = store.load_state().unwrap();
        store.save_state(&state).unwrap();
        let identity = store.load_or_generate_tls("localhost").unwrap();
        let desktop = Arc::new(MockDesktopBackend::default());
        let mut rt = HostRuntime::new(store, state, desktop, true, None);
        if managed {
            rt.system_service = true;
            rt.service_clipboard = Some(crate::service_clipboard::ServiceClipboard::new(
                true,
                || true,
            ));
            rt.service_gate = Some(tokio::sync::watch::channel(true).0);
        }
        let rt = Arc::new(rt);
        let server = start_tls_server("127.0.0.1:0", &identity, rt.clone())
            .await
            .unwrap();
        let mut roots = rustls::RootCertStore::empty();
        roots.add(identity.cert_der.clone().into()).unwrap();
        Self {
            _dir: dir,
            rt,
            server,
            roots: Arc::new(roots),
            certificate: super::certificate(&identity),
        }
    }
    #[allow(deprecated)]
    async fn connect(&self, version: &'static rustls::SupportedProtocolVersion) -> Wire {
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let config = rustls::ClientConfig::builder_with_provider(provider)
            .with_protocol_versions(&[version])
            .unwrap()
            .with_root_certificates(self.roots.clone())
            .with_no_client_auth();
        let tcp = TcpStream::connect(self.server.local_addr).await.unwrap();
        let mut stream = tokio_rustls::TlsConnector::from(Arc::new(config))
            .connect("localhost".try_into().unwrap(), tcp)
            .await
            .unwrap();
        let ask = json!({"version":1,"type":"locate","payload":{}});
        write_json(&mut stream, ask).await.unwrap();
        let n = stream.read_u32().await.unwrap();
        let mut data = vec![0; n as usize];
        stream.read_exact(&mut data).await.unwrap();
        let answer: Value = serde_json::from_slice(&data).unwrap();
        Wire {
            stream,
            certificate: self.certificate,
            location: answer["payload"].clone(),
        }
    }
    async fn wire(&self) -> Wire {
        self.connect(&rustls::version::TLS13).await
    }
    async fn code(&self, purpose: Purpose) -> String {
        self.rt.create_code(purpose, false).await.unwrap().to_string()
    }
    /// Up to the point where the client has verified the Host.
    async fn start(&self, code: &str) -> Started {
        let mut wire = self.wire().await;
        let entry = wire.pass();
        let (client, first) =
            Client::start(wire.binding(), Code::parse(code).unwrap(), Some(entry)).unwrap();
        wire.send(first).await;
        let verified = client.check(wire.receive().await).unwrap();
        Started { wire, verified }
    }
    async fn retry(&self, code: &str, attempt: [u8; 16]) -> Result<Started, Reason> {
        let wire = self.wire().await;
        let entry = Some(wire.pass());
        wire.retry(code, attempt, entry).await
    }
    async fn pair(&self, device: &SecretKey) -> (String, [u8; 16], String) {
        let code = self.code(Purpose::LongTerm).await;
        let started = self.start(&code).await;
        let attempt = started.verified.attempt();
        let token = started.finish(device).await.unwrap();
        (code, attempt, token)
    }
    fn used(&self) -> Option<(u8, u8)> {
        self.rt.codes().host.attempts()
    }
    fn saved(&self) -> Vec<crate::config::PairedClient> {
        self.rt.store.read_current().unwrap().paired_clients
    }
    async fn hello(&self, id: &str, token: &str) -> MessageBody {
        self.open_session(id, token).await.1
    }
    async fn open_session(&self, id: &str, token: &str) -> (ClientStream<TcpStream>, MessageBody) {
        let mut stream = self.plain().await;
        let hello = WireMessage::v1(MessageBody::Hello(Hello {
            client_id: id.into(),
            client_name: "App".into(),
            auth_token: token.into(),
            capabilities: Capabilities::default(),
            session: None,
        }));
        deskpane_protocol::write_message(&mut stream, &hello)
            .await
            .unwrap();
        let reply = deskpane_protocol::read_message(&mut stream)
            .await
            .unwrap()
            .unwrap()
            .body;
        (stream, reply)
    }
    /// Asks for a pairing in the old way, with a valid code.
    async fn six_digits(&self, name: &str) -> MessageBody {
        let code = self.rt.start_pairing_window(None, crate::pairing::CODE_TTL).await;
        let mut stream = self.plain().await;
        let request = WireMessage::v1(MessageBody::PairRequest(deskpane_protocol::PairRequest {
            client_id: name.into(),
            client_name: "App".into(),
            pairing_code: code,
        }));
        deskpane_protocol::write_message(&mut stream, &request)
            .await
            .unwrap();
        deskpane_protocol::read_message(&mut stream)
            .await
            .unwrap()
            .unwrap()
            .body
    }
    #[allow(deprecated)]
    async fn plain(&self) -> ClientStream<TcpStream> {
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let config = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(self.roots.clone())
            .with_no_client_auth();
        let tcp = TcpStream::connect(self.server.local_addr).await.unwrap();
        tokio_rustls::TlsConnector::from(Arc::new(config))
            .connect("localhost".try_into().unwrap(), tcp)
            .await
            .unwrap()
    }
}

impl Wire {
    fn pass(&self) -> Entry {
        serde_json::from_str(&json!({ "pass": self.location["pass"] }).to_string()).unwrap()
    }
    fn binding(&self) -> Connection {
        let exporter = self
            .stream
            .get_ref()
            .1
            .export_keying_material([0; 32], EXPORTER_LABEL, Some(b""))
            .unwrap();
        Connection::tls(self.certificate, Bytes(exporter))
    }
    async fn send(&mut self, message: Message) {
        write(&mut self.stream, message).await.unwrap();
    }
    async fn receive(&mut self) -> Message {
        read(&mut self.stream).await.unwrap()
    }
    async fn retry(
        mut self,
        code: &str,
        attempt: [u8; 16],
        entry: Option<Entry>,
    ) -> Result<Started, Reason> {
        let code = Code::parse(code).unwrap();
        let (client, first) =
            Client::retry_with(self.binding(), code, Purpose::LongTerm, attempt, entry).unwrap();
        self.send(first).await;
        match self.receive().await {
            Message::CodeError { reason } => Err(reason),
            reply => Ok(Started {
                verified: client.check(reply).unwrap(),
                wire: self,
            }),
        }
    }
    async fn result(&mut self) -> Result<String, Reason> {
        match self.receive().await {
            Message::CodeResult { token, .. } => Ok(token.0.clone()),
            Message::CodeError { reason } => Err(reason),
            _ => panic!("unexpected message"),
        }
    }
}

impl Started {
    async fn finish(self, device: &SecretKey) -> Result<String, Reason> {
        self.finish_with(Some(device), |_| ()).await
    }
    async fn finish_with(
        self,
        device: Option<&SecretKey>,
        change: impl FnOnce(&mut Message),
    ) -> Result<String, Reason> {
        let Self { mut wire, verified } = self;
        let mut last = finish(verified, device);
        change(&mut last);
        wire.send(last).await;
        wire.result().await
    }
}

fn finish(verified: Verified, device: Option<&SecretKey>) -> Message {
    verified.finish("App".into(), Kind::App, device).unwrap()
}

fn id(device: &SecretKey) -> String {
    deskpane_code::tls_device_id(&device.public())
}

async fn within<T>(work: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(25), work)
        .await
        .expect("the test hangs")
}

#[tokio::test]
async fn pairs_without_quic_and_connects_again() {
    within(async {
        let desk = Desk::new().await;
        let wire = desk.wire().await;
        assert!(wire.location["key"].is_null() && wire.location["pass"].is_string());
        drop(wire);

        let device = SecretKey::generate();
        let (_, _, token) = desk.pair(&device).await;
        let saved = desk.saved();
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].client_id, id(&device));
        assert_eq!(saved[0].auth_token, token);
        assert!(saved[0].terminal_enabled && saved[0].file_transfer_enabled);
        assert!(desk.rt.codes().host.is_paired(key(&id(&device))));
        assert!(!desk.rt.codes().host.is_paired(*device.public().as_bytes()));

        assert!(matches!(
            desk.hello(&id(&device), &token).await,
            MessageBody::Welcome(_)
        ));
        assert!(matches!(
            desk.hello(&id(&device), "wrong").await,
            MessageBody::Error(_)
        ));
        // The token belongs to TLS. The same key over QUIC is another name.
        assert!(matches!(
            desk.hello(&deskpane_iroh::device_id(device.public()), &token)
                .await,
            MessageBody::Error(_)
        ));
    })
    .await
}

#[tokio::test]
async fn panel_copies_pairs_and_revokes_without_quic() {
    use crate::local::{LocalHost, Reach, Request, Use};

    within(async {
        let desk = Desk::with_gate(true).await;
        let panel = LocalHost::new(desk.rt.clone(), String::new(), None, || None);
        let empty = panel.apply(Request::PrivateStatus {}).await.unwrap();
        assert_eq!(empty.access.as_ref().unwrap().reach, Reach::LocalOnly);
        assert!(!empty.allows_code(Use::Temporary));
        let request = empty.selected_code(Use::Pair, &empty).unwrap();
        let issued = panel.apply(request).await.unwrap();
        let current = panel.apply(Request::PrivateStatus {}).await.unwrap();
        let code = issued.selected_copy(&current, false, false).unwrap();
        assert_eq!(Some(&code), current.code.as_ref());
        assert!(issued.selected_copy(&current, true, false).is_none());
        assert!(empty.selected_code(Use::Pair, &current).is_none());

        let device = SecretKey::generate();
        let token = desk.start(&code).await.finish(&device).await.unwrap();
        let paired = panel.apply(Request::AccessStatus {}).await.unwrap();
        assert_eq!(paired.devices.len(), 1);
        let entry = &paired.devices[0];
        assert_eq!(entry.id, id(&device));
        assert_eq!(entry.description(), (deskpane_i18n::app_kind(), "App"));
        assert!(!entry.over_iroh());
        assert!(issued.selected_copy(&paired, false, false).is_none());
        let (mut session, reply) = desk.open_session(&entry.id, &token).await;
        assert!(matches!(reply, MessageBody::Welcome(_)));

        panel
            .apply(Request::Revoke {
                id: entry.id.clone(),
            })
            .await
            .unwrap();
        // A revoked desktop can close directly or send a final error first.
        tokio::time::timeout(Duration::from_secs(2), async {
            while let Some(message) = deskpane_protocol::read_message(&mut session).await.unwrap() {
                if let MessageBody::Error(e) = message.body {
                    assert!(e.fatal && e.code == deskpane_protocol::ErrorCode::Unauthorized);
                }
            }
        })
        .await
        .expect("the revoked TLS session stayed open");
        assert!(matches!(
            desk.hello(&entry.id, &token).await,
            MessageBody::Error(e) if e.code == deskpane_protocol::ErrorCode::Unauthorized
        ));
        assert!(panel
            .apply(Request::AccessStatus {})
            .await
            .unwrap()
            .devices
            .is_empty());
        assert!(desk.saved().is_empty());
    })
    .await
}

#[tokio::test]
async fn void_before_tls_claim_rejects_the_finish() {
    within(async {
        let desk = Desk::with_gate(true).await;
        let code = desk.code(Purpose::LongTerm).await;
        let started = desk.start(&code).await;
        desk.rt.revoke_code().await;
        assert_eq!(started.finish(&SecretKey::generate()).await, Err(Reason::Refused));
        assert!(desk.saved().is_empty());
    })
    .await
}

#[tokio::test]
async fn disconnect_stops_an_unclaimed_tls_exchange() {
    use crate::local::{LocalHost, Request};

    within(async {
        let desk = Desk::with_gate(true).await;
        let panel = LocalHost::new(desk.rt.clone(), String::new(), None, || None);
        let code = desk.code(Purpose::LongTerm).await;
        let mut started = desk.start(&code).await;
        panel.apply(Request::Disconnect {}).await.unwrap();
        let closed = tokio::time::timeout(Duration::from_secs(2), started.wire.stream.read_u8()).await;
        assert!(matches!(closed, Ok(Err(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof));
        assert!(desk.saved().is_empty());
        desk.start(&code).await.finish(&SecretKey::generate()).await.unwrap();
    })
    .await
}

#[tokio::test]
async fn a_temporary_code_is_refused_and_stays_valid() {
    within(async {
        let desk = Desk::new().await;
        assert!(desk.rt.create_code(Purpose::Temporary, false).await.is_none());
        // The Host has QUIC, but the client does not get through to it.
        desk.rt.codes().endpoint = crate::pairing::CodeEndpoint::from_sockets(
            SecretKey::generate().public(),
            &[([127, 0, 0, 1], 9).into()],
        );
        let code = desk.code(Purpose::Temporary).await;
        for _ in 0..6 {
            let started = desk.start(&code).await;
            assert_eq!(desk.used(), Some((1, 1)));
            assert_eq!(
                started.finish_with(None, |_| ()).await,
                Err(Reason::DirectRequired)
            );
            assert_eq!(desk.used(), Some((0, 0)));
        }
        assert!(desk.saved().is_empty());
        assert!(desk.rt.state.lock().await.temporary.is_empty());
        assert!(desk.rt.codes().guests.is_empty());
    })
    .await
}

#[tokio::test]
async fn an_attempt_starts_only_with_a_fresh_pass() {
    within(async {
        let desk = Desk::new().await;
        let device = SecretKey::generate();
        let (code, attempt, token) = desk.pair(&device).await;
        let next = desk.code(Purpose::LongTerm).await;
        let old = desk.wire().await;
        let pass = || old.pass();

        // Neither kind learns more than that it may not start.
        for known in [attempt, [9; 16]] {
            let wire = desk.wire().await;
            assert_eq!(
                wire.retry(&code, known, None).await.err(),
                Some(Reason::Refused)
            );
        }
        let mut wire = desk.wire().await;
        let (_, first) = Client::start(wire.binding(), Code::parse(&next).unwrap(), None).unwrap();
        wire.send(first).await;
        assert_eq!(wire.result().await, Err(Reason::Refused));

        let retried = desk.wire().await.retry(&code, attempt, Some(pass())).await;
        assert_eq!(retried.unwrap().finish(&device).await, Ok(token));
        let wire = desk.wire().await;
        assert_eq!(
            wire.retry(&code, attempt, Some(pass())).await.err(),
            Some(Reason::Refused)
        );
        assert_eq!(desk.used(), Some((0, 0)));
    })
    .await
}

/// The finish never arrives, and then it arrives too late.
#[tokio::test]
async fn a_retry_ends_an_attempt_without_a_finish() {
    within(async {
        let desk = Desk::new().await;
        let other = SecretKey::generate();
        let (_, _, others) = desk.pair(&other).await;
        let device = SecretKey::generate();
        let (_, _, earlier) = desk.pair(&device).await;
        let code = desk.code(Purpose::LongTerm).await;

        let lost = desk.start(&code).await;
        let attempt = lost.verified.attempt();
        drop(lost);
        assert_eq!(
            desk.retry(&code, attempt).await.err(),
            Some(Reason::RetryUnknown)
        );
        assert_eq!(desk.used(), Some((1, 1)));

        let late = desk.start(&code).await;
        assert_eq!(
            desk.retry(&code, late.verified.attempt()).await.err(),
            Some(Reason::RetryUnknown)
        );
        assert_eq!(late.finish(&device).await, Err(Reason::Refused));
        assert_eq!(desk.used(), Some((2, 2)));
        assert!(matches!(
            desk.hello(&id(&device), &earlier).await,
            MessageBody::Welcome(_)
        ));

        // The code still works, and the other device was never touched.
        let token = desk.start(&code).await.finish(&device).await.unwrap();
        assert!(token != earlier && desk.saved().len() == 2);
        assert!(matches!(
            desk.hello(&id(&other), &others).await,
            MessageBody::Welcome(_)
        ));
    })
    .await
}

#[tokio::test]
async fn a_lost_answer_is_repeated_with_the_same_token() {
    within(async {
        let desk = Desk::new().await;
        let device = SecretKey::generate();
        let code = desk.code(Purpose::LongTerm).await;
        let Started { mut wire, verified } = desk.start(&code).await;
        let attempt = verified.attempt();
        wire.send(finish(verified, Some(&device))).await;
        drop(wire);
        while desk.saved().is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let next = desk.code(Purpose::LongTerm).await;
        let before = desk.saved();
        for _ in 0..7 {
            let retried = desk.retry(&code, attempt).await.unwrap();
            assert_eq!(
                retried.finish(&device).await.unwrap(),
                before[0].auth_token
            );
        }
        assert_eq!(desk.saved(), before);
        assert_eq!(desk.used(), Some((0, 0)));
        // The unused code was not touched either.
        desk.start(&next).await.finish(&device).await.unwrap();
        assert_eq!(desk.saved().len(), 1);
        // The newer pairing took the place of the earlier one.
        assert_eq!(
            desk.retry(&code, attempt).await.err(),
            Some(Reason::RetryUnknown)
        );
    })
    .await
}

#[tokio::test]
async fn another_device_gets_nothing_and_uses_up_only_this_result() {
    within(async {
        let desk = Desk::new().await;
        let (device, stranger) = (SecretKey::generate(), SecretKey::generate());

        // A signature belongs to one connection.
        let code = desk.code(Purpose::LongTerm).await;
        let source = desk.start(&code).await;
        let attempt = source.verified.attempt();
        let mut wire = source.wire;
        let last = finish(source.verified, Some(&device));
        let Message::CodeFinish { device: copy, .. } = &last else {
            panic!()
        };
        let copy = serde_json::to_string(copy).unwrap();
        wire.send(last).await;
        let token = wire.result().await.unwrap();
        let replay = |message: &mut Message| {
            let Message::CodeFinish { device, .. } = message else {
                panic!()
            };
            *device = serde_json::from_str(&copy).unwrap();
        };

        // New attempts: the code stays valid and the attempt is spent.
        let next = desk.code(Purpose::LongTerm).await;
        let refused = desk.start(&next).await.finish_with(Some(&stranger), replay);
        assert_eq!(refused.await, Err(Reason::Refused));
        let refused = desk.start(&next).await.finish_with(Some(&stranger), |m| {
            if let Message::CodeFinish { device, .. } = m {
                *device = None
            }
        });
        assert_eq!(refused.await, Err(Reason::Refused));
        assert_eq!(desk.used(), Some((2, 2)));

        // Retries by a stranger who knows the code and the attempt.
        for n in 0..4 {
            let started = desk.retry(&code, attempt).await.unwrap();
            let answer = match n {
                0 => started.finish_with(Some(&stranger), replay).await,
                1 => {
                    let unsigned = |m: &mut Message| {
                        if let Message::CodeFinish { device, .. } = m {
                            *device = None
                        }
                    };
                    started.finish_with(Some(&stranger), unsigned).await
                }
                // It leaves after the Host has proven itself.
                2 => continue,
                _ => started.finish(&stranger).await,
            };
            assert_eq!(answer, Err(Reason::RetryUnknown));
        }
        // The device itself is still answered and gets its attempt back.
        let right = desk.retry(&code, attempt).await.unwrap();
        assert_eq!(right.finish(&device).await, Ok(token.clone()));
        let fifth = desk.retry(&code, attempt).await.unwrap();
        assert_eq!(fifth.finish(&stranger).await, Err(Reason::RetryUnknown));
        assert_eq!(
            desk.retry(&code, attempt).await.err(),
            Some(Reason::RetryUnknown)
        );
        assert_eq!(desk.used(), Some((2, 2)));
        let saved = desk.saved();
        assert!(saved.len() == 1 && saved[0].auth_token == token);
        assert!(matches!(
            desk.hello(&id(&device), &token).await,
            MessageBody::Welcome(_)
        ));
    })
    .await
}

#[tokio::test]
async fn a_retry_waits_for_the_disk() {
    for (success, patient) in [(true, true), (true, false), (false, true)] {
        within(async {
            let desk = Desk::new().await;
            let device = SecretKey::generate();
            let (_, _, earlier) = desk.pair(&device).await;
            let code = desk.code(Purpose::LongTerm).await;
            let stalled = desk.rt.store.stall_next_save();
            let Started { mut wire, verified } = desk.start(&code).await;
            let attempt = verified.attempt();
            wire.send(finish(verified, Some(&device))).await;
            let release = stalled.await.unwrap();
            if !success {
                desk.rt.store.fail_next_write();
            }
            drop(wire);

            {
                let waiting = desk.retry(&code, attempt);
                tokio::pin!(waiting);
                let early = tokio::time::timeout(Duration::from_millis(300), &mut waiting);
                assert!(early.await.is_err());
                if patient {
                    release.send(()).unwrap();
                    let answer = waiting.await;
                    if success {
                        answer.unwrap().finish(&device).await.unwrap();
                    } else {
                        assert_eq!(answer.err(), Some(Reason::RetryUnknown));
                    }
                } else {
                    // The client gives up and comes back later.
                    release.send(()).unwrap();
                }
            }
            if success {
                let again = desk.retry(&code, attempt).await.unwrap();
                let token = again.finish(&device).await.unwrap();
                assert_eq!(desk.saved()[0].auth_token, token);
                assert_ne!(token, earlier);
            } else {
                assert!(matches!(
                    desk.hello(&id(&device), &earlier).await,
                    MessageBody::Welcome(_)
                ));
                assert_eq!(desk.used(), Some((0, 0)));
                desk.start(&code).await.finish(&device).await.unwrap();
            }
        })
        .await
    }
}

#[tokio::test]
async fn results_stay_with_their_kind_of_connection() {
    within(async {
        let desk = Desk::new().await;
        let device = SecretKey::generate();
        let (code, attempt, _) = desk.pair(&device).await;
        let host = SecretKey::generate().public();
        let quic = || Connection::new(host, device.public(), Bytes([3; 32]));
        let (_, first) = Client::retry(
            quic(),
            Code::parse(&code).unwrap(),
            Purpose::LongTerm,
            attempt,
        )
        .unwrap();
        let request = Request::parse(quic(), first).unwrap();
        let start = Start::from_request(&request, false).unwrap();
        let answer = desk.rt.codes().host.begin(now(), start, None);
        assert!(matches!(
            answer,
            Err(deskpane_host_core::Error::RetryUnknown)
        ));
    })
    .await
}

/// The watcher of the QUIC endpoint is not running here.
#[tokio::test]
async fn a_lost_save_is_settled_without_quic() {
    for committed in [false, true] {
        within(async {
            let desk = Desk::new().await;
            let device = SecretKey::generate();
            desk.pair(&device).await;
            let old = desk.saved();
            let code = desk.code(Purpose::LongTerm).await;
            let started = desk.start(&code).await;
            desk.rt
                .saves
                .lose_result
                .store(true, std::sync::atomic::Ordering::Relaxed);
            if !committed {
                desk.rt.store.fail_next_write();
            }
            assert_eq!(started.finish(&device).await, Err(Reason::Refused));
            let place = key(&id(&device));
            while desk.rt.codes().checking.contains(&place) {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            assert_eq!(desk.saved(), if committed { vec![] } else { old });
            assert_eq!(desk.rt.codes().host.is_paired(place), !committed);
            // The same device again, right after a pairing that was saved.
            desk.pair(&device).await;
            let code = desk.code(Purpose::LongTerm).await;
            let started = desk.start(&code).await;
            desk.rt
                .saves
                .lose_result
                .store(true, std::sync::atomic::Ordering::Relaxed);
            assert_eq!(started.finish(&device).await, Err(Reason::Refused));
            while desk.rt.codes().checking.contains(&place) {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            assert!(desk.saved().is_empty() && !desk.rt.codes().host.is_paired(place));
        })
        .await
    }
}

#[tokio::test]
async fn an_exchange_needs_tls_1_3_and_a_question_first() {
    within(async {
        let desk = Desk::new().await;
        let code = desk.code(Purpose::LongTerm).await;
        let mut wire = desk.connect(&rustls::version::TLS12).await;
        let entry = wire.pass();
        let (_, first) =
            Client::start(wire.binding(), Code::parse(&code).unwrap(), Some(entry)).unwrap();
        let _ = write(&mut wire.stream, first).await;
        assert!(read(&mut wire.stream).await.is_err());

        let source = desk.wire().await;
        let (_, first) = Client::start(
            source.binding(),
            Code::parse(&code).unwrap(),
            Some(source.pass()),
        )
        .unwrap();
        let mut stream = desk.plain().await;
        write(&mut stream, first).await.unwrap();
        // The control protocol answers. It knows no such message.
        assert!(matches!(
            deskpane_protocol::read_message(&mut stream).await,
            Ok(Some(WireMessage {
                body: MessageBody::Error(_),
                ..
            }))
        ));
        assert_eq!(desk.used(), Some((0, 0)));
    })
    .await
}

#[tokio::test]
async fn closing_the_service_ends_a_waiting_connection() {
    within(async {
        let desk = Desk::with_gate(true).await;
        let mut wire = desk.wire().await;
        desk.rt.service_gate.as_ref().unwrap().send_replace(false);
        assert!(read(&mut wire.stream).await.is_err());
    })
    .await
}

/// On one runtime thread, which the look at the network interfaces must not
/// take. Its result still decides about a client without a pass.
#[tokio::test]
async fn a_slow_look_at_the_network_delays_nobody_else() {
    const SLOW: Duration = Duration::from_millis(1500);
    fn near(_: SocketAddr, _: SocketAddr) -> bool {
        std::thread::sleep(SLOW);
        true
    }
    fn far(_: SocketAddr, _: SocketAddr) -> bool {
        std::thread::sleep(SLOW);
        false
    }
    within(async {
        let desk = Desk::new().await;
        let code = desk.code(Purpose::LongTerm).await;
        for (scan, admitted) in [(far as fn(_, _) -> _, false), (near, true)] {
            desk.rt.codes().scan = Some(scan);
            let mut wire = desk.wire().await;
            let code = Code::parse(&code).unwrap();
            let (client, first) = Client::start(wire.binding(), code, None).unwrap();
            let start = tokio::time::Instant::now();
            wire.send(first).await;
            let reply = wire.receive();
            tokio::pin!(reply);
            tokio::select! {
                _ = &mut reply => panic!("answered before the look at the network"),
                () = tokio::time::sleep(SLOW / 5) => (),
            }
            assert!(start.elapsed() < SLOW, "the runtime thread was taken");
            let reply = reply.await;
            assert!(start.elapsed() >= SLOW);
            assert_eq!(client.check(reply).is_ok(), admitted);
        }
    })
    .await
}

/// The panel withdraws the code between the save and its acceptance, and the
/// removal cannot be saved at first.
#[tokio::test]
async fn a_stopped_replacement_leaves_the_earlier_pairing_in_use() {
    use std::sync::atomic::Ordering;
    within(async {
        let desk = Desk::with_gate(true).await;
        let device = SecretKey::generate();
        let (code, attempt, earlier) = desk.pair(&device).await;
        let old = desk.saved();
        let (tx, committed) = tokio::sync::oneshot::channel();
        *desk.rt.saves.committed.lock().unwrap() = Some(tx);
        let second = desk.code(Purpose::LongTerm).await;
        let Started { mut wire, verified } = desk.start(&second).await;
        let stopped = verified.attempt();
        wire.send(finish(verified, Some(&device))).await;
        let resume = committed.await.unwrap();
        assert_ne!(desk.saved(), old);
        let admitted = async || {
            let answer = desk.hello(&id(&device), &earlier).await;
            matches!(answer, MessageBody::Welcome(_))
        };

        desk.rt.revoke_code().await;
        desk.rt.store.fail_next_write();
        // The next turn is for this test. The running Host tries again every
        // second and has to wait.
        let turn = desk.rt.hold_saves();
        tokio::pin!(turn);
        tokio::select! {
            biased;
            _ = &mut turn => panic!("the pairing no longer holds its turn"),
            () = std::future::ready(()) => (),
        }
        resume.send(()).unwrap();
        let turn = turn.await;
        assert_eq!(wire.result().await, Err(Reason::Refused));
        assert_ne!(desk.saved(), old, "the removal is not saved yet");
        assert_eq!(desk.rt.state.lock().await.paired_clients, old);
        let unknown = desk.retry(&second, stopped).await.err();
        assert_eq!(unknown, Some(Reason::RetryUnknown));
        // A verified retry of the earlier attempt waits and is not used up.
        desk.rt.saves.impatient.store(true, Ordering::Relaxed);
        for _ in 0..6 {
            let retried = desk.retry(&code, attempt).await.unwrap();
            assert_eq!(retried.finish(&device).await, Err(Reason::Busy));
        }
        desk.rt.saves.impatient.store(false, Ordering::Relaxed);
        let answer = desk.retry(&code, attempt).await.unwrap().finish(&device);
        tokio::pin!(answer);
        tokio::select! {
            answer = &mut answer => panic!("did not wait: {answer:?}"),
            () = tokio::time::sleep(Duration::from_millis(200)) => (),
        }
        drop(turn);
        desk.rt.synchronize().await.unwrap();
        assert_eq!(answer.await, Ok(earlier.clone()));
        assert_eq!(desk.saved(), old);
        assert!(admitted().await);
    })
    .await
}

/// At the limit a known device may replace its own pairing, because it proves
/// its key. A new one finds no room, also under the name of a known one.
#[tokio::test]
async fn a_full_host_lets_a_paired_device_pair_again() {
    within(async {
        let desk = Desk::with_gate(true).await;
        let device = SecretKey::generate();
        let (_, _, earlier) = desk.pair(&device).await;
        let known = desk.saved().remove(0);
        desk.rt
            .change_state(None, move |state| {
                for n in 1..crate::local::MAX_DEVICES {
                    state.paired_clients.push(crate::config::PairedClient {
                        client_id: format!("old-{n}"),
                        ..known.clone()
                    });
                }
                Some(())
            })
            .await
            .unwrap();
        assert_eq!(desk.saved().len(), crate::local::MAX_DEVICES);

        let code = desk.code(Purpose::LongTerm).await;
        let stranger = SecretKey::generate();
        let refused = desk.start(&code).await.finish(&stranger).await;
        assert_eq!(refused, Err(Reason::Busy));
        // The code is still valid.
        let token = desk.start(&code).await.finish(&device).await.unwrap();
        assert_ne!(token, earlier);
        let saved = desk.saved();
        assert_eq!(saved.len(), crate::local::MAX_DEVICES);
        let own: Vec<_> = saved.iter().filter(|c| c.client_id == id(&device)).collect();
        assert!(own.len() == 1 && own[0].auth_token == token);
        assert!(!saved.iter().any(|c| c.client_id == id(&stranger)));
        assert!(matches!(
            desk.hello(&id(&device), &token).await,
            MessageBody::Welcome(_)
        ));
        assert!(matches!(
            desk.hello(&id(&device), &earlier).await,
            MessageBody::Error(_)
        ));

        // Names alone prove nothing, whether they are free or not.
        for name in ["old-1", "new"] {
            let answer = desk.six_digits(name).await;
            let MessageBody::PairResponse(answer) = answer else {
                panic!("{answer:?}")
            };
            assert_eq!(answer.reason.as_deref(), Some("pairing_device_limit"));
        }
    })
    .await
}

#[tokio::test]
async fn six_digits_never_pair_under_the_name_of_a_proven_device() {
    within(async {
        let desk = Desk::new().await;
        let device = SecretKey::generate();
        let (_, _, token) = desk.pair(&device).await;
        let before = desk.saved();
        for name in [id(&device), id(&SecretKey::generate()), "tls:anything".into()] {
            let answer = desk.six_digits(&name).await;
            assert!(matches!(answer, MessageBody::Error(_)), "{answer:?}");
            assert_eq!(desk.saved(), before);
        }
        assert!(matches!(
            desk.hello(&id(&device), &token).await,
            MessageBody::Welcome(_)
        ));
        let answer = desk.six_digits("OLD-CLIENT").await;
        assert!(matches!(answer, MessageBody::PairResponse(a) if a.approved));
    })
    .await
}

#[tokio::test]
async fn devices_with_the_same_name_can_be_told_apart() {
    within(async {
        let desk = Desk::new().await;
        let devices = [SecretKey::generate(), SecretKey::generate()];
        for device in &devices {
            desk.pair(device).await;
        }
        let saved = desk.saved();
        for (client, device) in saved.iter().zip(&devices) {
            let [a, b, c, d, ..] = key(&id(device));
            assert_eq!(client.client_name, "App");
            assert_eq!(
                crate::short_id::display_name(client, &saved),
                format!("App · {a:02x}{b:02x}{c:02x}{d:02x}")
            );
        }
    })
    .await
}

/// Taking the pairing away also takes back its result.
#[tokio::test]
async fn a_retry_after_a_revocation_gets_nothing() {
    within(async {
        let desk = Desk::new().await;
        let device = SecretKey::generate();
        let (code, attempt, token) = desk.pair(&device).await;
        let again = desk.retry(&code, attempt).await.unwrap();
        assert_eq!(again.finish(&device).await, Ok(token.clone()));
        // This one has already proven the code when the owner decides.
        let late = desk.retry(&code, attempt).await.unwrap();
        desk.rt.revoke_client(&id(&device)).await.unwrap();
        assert_eq!(late.finish(&device).await, Err(Reason::RetryUnknown));
        assert_eq!(
            desk.retry(&code, attempt).await.err(),
            Some(Reason::RetryUnknown)
        );
        assert!(desk.saved().is_empty());
        assert!(matches!(
            desk.hello(&id(&device), &token).await,
            MessageBody::Error(_)
        ));
    })
    .await
}

/// Changing the kind of connection buys no more guesses.
#[tokio::test]
async fn wrong_codes_over_tls_and_quic_count_together() {
    use deskpane_iroh::{iroh::endpoint::presets, Endpoint, EndpointAddr, RelayMode};
    within(async {
        let desk = Desk::new().await;
        let server =
            crate::iroh_server::IrohServer::start_with_options(desk.rt.clone(), 0, true)
                .await
                .unwrap()
                .unwrap();
        let code = desk.code(Purpose::LongTerm).await;
        let wrong = if code == "AAA-AAA" { "AAA-AAB" } else { "AAA-AAA" };
        let endpoint = Endpoint::builder(presets::Minimal)
            .clear_ip_transports()
            .bind_addr((std::net::Ipv4Addr::LOCALHOST, 0))
            .unwrap()
            .relay_mode(RelayMode::Disabled)
            .bind()
            .await
            .unwrap();
        // Whether the Host proves that it knows this code.
        let guess = async |quic: bool, code: &str| {
            let mut wire = desk.wire().await;
            let (entry, code) = (Some(wire.pass()), Code::parse(code).unwrap());
            if !quic {
                let (client, first) = Client::start(wire.binding(), code, entry).unwrap();
                wire.send(first).await;
                return client.check(wire.receive().await).is_ok();
            }
            let key = wire.location["key"].as_str().unwrap().parse().unwrap();
            let port = wire.location["port"].as_u64().unwrap() as u16;
            let addr = EndpointAddr::new(key).with_ip_addr(([127, 0, 0, 1], port).into());
            let conn = endpoint.connect(addr, crate::short_id::ALPN).await.unwrap();
            let mut exporter = Bytes([0; 32]);
            conn.export_keying_material(&mut exporter.0, EXPORTER_LABEL, b"")
                .unwrap();
            let binding = Connection::new(conn.remote_id(), endpoint.id(), exporter);
            let (client, first) = Client::start(binding, code, entry).unwrap();
            let (mut send, mut receive) = conn.open_bi().await.unwrap();
            write(&mut send, first).await.unwrap();
            client.check(read(&mut receive).await.unwrap()).is_ok()
        };
        for n in 1..=5 {
            assert!(!guess(n % 2 == 0, wrong).await);
            assert_eq!(desk.used(), Some((n, n)));
        }
        // The Host does not say that the guesses are used up. From now on the
        // right code is wrong too.
        for quic in [false, true] {
            assert!(!guess(quic, &code).await);
        }
        let next = desk.code(Purpose::LongTerm).await;
        for quic in [false, true] {
            assert!(guess(quic, &next).await);
        }
        assert!(desk.saved().is_empty());
        server.shutdown().await;
    })
    .await
}

/// Opens connections that say nothing until the first of them has to go. By
/// then every older one that could be replaced is gone as well.
async fn crowd(desk: &Desk) -> Vec<TcpStream> {
    let mut crowd = Vec::new();
    for _ in 0..100 {
        crowd.push(TcpStream::connect(desk.server.local_addr).await.unwrap());
    }
    assert!(!matches!(crowd[0].read(&mut [0]).await, Ok(1..)));
    crowd
}

#[tokio::test]
async fn a_crowd_only_replaces_a_pairing_before_its_proof() {
    within(async {
        let desk = Desk::new().await;
        let code = desk.code(Purpose::LongTerm).await;
        let mut early = desk.start(&code).await;
        let strangers = crowd(&desk).await;
        assert!(read(&mut early.wire.stream).await.is_err(), "it was replaced");
        assert!(desk.saved().is_empty());
        drop(strangers);

        // The same code still works. This time the crowd comes after the proof.
        let stall = desk.rt.store.stall_next_save();
        let started = desk.start(&code).await;
        let device = SecretKey::generate();
        let pairing = started.finish(&device);
        tokio::pin!(pairing);
        let resume = tokio::select! {
            result = &mut pairing => panic!("{result:?}"),
            resume = stall => resume.unwrap(),
        };
        let _strangers = crowd(&desk).await;
        drop(resume);
        let token = pairing.await.unwrap();
        let answer = desk.hello(&id(&device), &token).await;
        assert!(matches!(answer, MessageBody::Welcome(_)), "{answer:?}");
    })
    .await
}

/// Its place is taken while its proof is on the way. Here nothing else ends the
/// connection, so only the check after the proof keeps the code.
#[tokio::test]
async fn a_proof_that_comes_after_the_replacement_uses_up_nothing() {
    within(async {
        let mut desk = Desk::new().await;
        let code = desk.code(Purpose::LongTerm).await;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let real = std::mem::replace(
            &mut desk.server.local_addr,
            listener.local_addr().unwrap(),
        );
        let arrivals = crate::arrivals::Arrivals::default();
        let (arrival, closed) = arrivals.enter([127, 0, 0, 1].into()).unwrap();
        let identity = desk.rt.store.load_or_generate_tls("localhost").unwrap();
        let acceptor = crate::server::build_tls_acceptor(&identity).unwrap();
        let (rt, certificate) = (desk.rt.clone(), desk.certificate);
        let host = tokio::spawn(async move {
            let (stream, peer) = listener.accept().await.unwrap();
            let stream = acceptor.accept(stream).await.unwrap();
            serve(stream, rt, peer, certificate, &arrival).await;
        });
        let started = desk.start(&code).await;
        let _crowd: Vec<_> =
            (0..100).map(|_| arrivals.enter([127, 0, 0, 1].into()).unwrap()).collect();
        closed.await;
        let device = SecretKey::generate();
        assert_eq!(started.finish(&device).await, Err(Reason::Busy));
        host.await.unwrap();
        assert!(desk.saved().is_empty());

        desk.server.local_addr = real;
        desk.start(&code).await.finish(&device).await.unwrap();
        assert_eq!(desk.saved().len(), 1);
    })
    .await
}
