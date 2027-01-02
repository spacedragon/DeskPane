mod tls;

use super::*;
use crate::transport::{
    DeskPaneTransport, HostClientEvent, HostSessionClient, HostTransport,
    client::{Opening, Refusal},
    directory::tests::{http, record, serve},
};
use deskpane_code::Request as Asked;
use deskpane_host::{
    config::HostStore, desktop::mock::MockDesktopBackend, iroh_server::IrohServer,
    server::RunningHostServer, session::HostRuntime,
};
use deskpane_iroh::{RelayUrl, iroh::endpoint::presets, load_secret};
use std::{
    path::Path,
    sync::atomic::{AtomicUsize, Ordering},
};
use tokio::time::{sleep, timeout};

/// A Host of this repository, on loopback only.
pub(crate) struct Host {
    pub rt: Arc<HostRuntime>,
    pub tls: RunningHostServer,
    _dir: tempfile::TempDir,
    quic: Option<IrohServer>,
}

impl Host {
    pub(crate) async fn start(name: &str) -> Self {
        Self::start_with(name, |_| {}).await
    }

    pub(crate) async fn start_with(name: &str, set: impl FnOnce(&mut HostRuntime)) -> Self {
        let mut host = Self::prepare(name, set).await;
        let quic = IrohServer::start_with_options(host.rt.clone(), 0, true).await;
        host.quic = Some(quic.unwrap().unwrap());
        host
    }

    async fn without_quic(name: &str) -> Self {
        Self::prepare(name, |_| {}).await
    }

    async fn prepare(name: &str, set: impl FnOnce(&mut HostRuntime)) -> Self {
        assert!(deskpane_iroh::loopback_only());
        let dir = tempfile::tempdir().unwrap();
        let store = HostStore::new(dir.path()).unwrap();
        let mut state = store.load_state().unwrap();
        state.host_name = name.into();
        store.save_state(&state).unwrap();
        let identity = store.load_or_generate_tls(name).unwrap();
        let desktop = Arc::new(MockDesktopBackend::default());
        let mut rt = HostRuntime::new(store, state, desktop, None);
        rt.video_stream_provider = None;
        rt.audio_stream_provider = None;
        rt.scene_source = None;
        rt.gamepad_source = None;
        // Never the real folder for downloads.
        let files = dir.path().canonicalize().unwrap().join("files");
        std::fs::create_dir(&files).unwrap();
        rt.file_transfer_root = Some(files);
        set(&mut rt);
        let rt = Arc::new(rt);
        let tls = deskpane_host::server::start_tls_server("127.0.0.1:0", &identity, rt.clone());
        let tls = tls.await.unwrap();
        Self { rt, tls, _dir: dir, quic: None }
    }

    /// Restarts QUIC with this relay, as after a change of the setting.
    pub(crate) async fn use_relay(&mut self, relay: &RelayUrl) {
        if let Some(quic) = self.quic.take() {
            quic.shutdown().await;
        }
        let config = serde_json::json!({ "relay_url": relay.to_string(), "directory_url": "off" });
        std::fs::write(self._dir.path().join("iroh.json"), config.to_string()).unwrap();
        let quic = IrohServer::start_with_options(self.rt.clone(), 0, false).await;
        self.quic = Some(quic.unwrap().unwrap());
        timeout(Duration::from_secs(10), async {
            while self.quic.as_ref().unwrap().status().relay_url.is_none() {
                sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .expect("the relay");
    }

    pub(crate) fn key(&self) -> SecretKey {
        load_secret(&self._dir.path().join("host_iroh.key")).unwrap()
    }

    pub(crate) fn way(&self) -> Way {
        Way::Address { host: "127.0.0.1".into(), port: self.tls.local_addr.port() }
    }

    pub(crate) async fn code(&self, purpose: Purpose) -> String {
        self.rt.create_code(purpose, false).await.unwrap().to_string()
    }

    pub(crate) fn quic(&self) -> SocketAddr {
        self.quic.as_ref().unwrap().bound_sockets()[0]
    }

    /// This Host, reached through another local address.
    pub(crate) fn behind(&self, addr: SocketAddr) -> String {
        let id = self.quic.as_ref().unwrap().status().endpoint_id.parse().unwrap();
        let addr = EndpointAddr::new(id).with_ip_addr(addr);
        format!("{PREFIX}{}", EndpointTicket::new(addr))
    }

    async fn paired(&self) -> Vec<(String, String)> {
        let state = self.rt.state.lock().await;
        state.paired_clients.iter().map(|c| (c.client_id.clone(), c.auth_token.clone())).collect()
    }

    pub(crate) async fn free(&self) {
        timeout(Duration::from_secs(5), async {
            while self.rt.active_session_client_id.lock().await.is_some() {
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the desktop became free");
    }
}

/// The app, with its own profile directory.
struct App {
    dir: tempfile::TempDir,
    codes: Codes,
}

impl App {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        Self { codes: Self::open(dir.path(), None), dir }
    }

    // A long-term code can fall back to TLS even on a Host with QUIC.
    // Dial the saved route with the same transport as the controller.
    fn desk(&self) -> Desk {
        Desk::new(DeskPaneTransport(self.codes.device.clone()))
    }

    /// What a start of the app reads from its profile.
    fn open(dir: &Path, cut: Option<Cut>) -> Codes {
        let mut codes = Codes::new(
            IrohTransport::new(dir.join("client_iroh.key")),
            Arc::new(Directory::new("off")),
            Arc::new(PendingStore::new(dir.join("client_pending.json"))),
        );
        codes.cut = cut;
        codes
    }

    fn restart(&mut self, cut: Option<Cut>) {
        self.codes = Self::open(self.dir.path(), cut);
    }

    async fn enter(&self, way: Way, code: &str) -> Result<Granted, Failure> {
        self.run(Plan::New(way), code).await
    }

    async fn retry(&self, entry: Pending, code: &str) -> Result<Granted, Failure> {
        self.run(Plan::Retry(Box::new(entry.into())), code).await
    }

    async fn run(&self, plan: Plan, code: &str) -> Result<Granted, Failure> {
        let request = Request { plan, code: Zeroizing::new(code.into()), name: "Client".into() };
        timeout(Duration::from_secs(60), self.codes.run(request)).await.unwrap()
    }

    fn files(&self) -> Vec<String> {
        let list = std::fs::read_dir(self.dir.path()).unwrap();
        let mut names: Vec<_> =
            list.map(|f| f.unwrap().file_name().into_string().unwrap()).collect();
        names.sort();
        names
    }

    fn key(&self) -> Vec<u8> {
        std::fs::read(self.dir.path().join("client_iroh.key")).unwrap()
    }
}

/// Another app that enters a code.
pub(crate) async fn enter(way: Way, code: &str) -> Result<Granted, Failure> {
    App::new().enter(way, code).await
}

/// Another app that is paired with a long-term code, and its files.
pub(crate) async fn pair(way: Way, code: &str) -> (PairedHostRecord, Desk, tempfile::TempDir) {
    let app = App::new();
    let granted = app.enter(way, code).await.unwrap();
    (granted.record, app.desk(), app.dir)
}

pub(crate) struct Desk {
    pub client: HostSessionClient,
    events: async_channel::Receiver<HostClientEvent>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Seen {
    Connected(String),
    Refused(Refusal),
    Error(String),
    Ended,
}

impl Desk {
    pub(crate) fn new(transport: impl HostTransport + 'static) -> Self {
        let (client, events) = HostSessionClient::new(Arc::new(transport));
        client.set_local_clipboard(false);
        Self { client, events }
    }

    pub(crate) async fn open(&self, record: &PairedHostRecord, opening: Opening) -> Seen {
        self.client.connect_desktop(record.clone(), "legacy".into(), "Client".into(), opening);
        self.next().await
    }

    pub(crate) async fn next(&self) -> Seen {
        timeout(Duration::from_secs(20), async {
            loop {
                match self.events.recv().await.unwrap() {
                    HostClientEvent::Connected { welcome, .. } => {
                        return Seen::Connected(welcome.host_name);
                    }
                    HostClientEvent::Refused { why, .. } => return Seen::Refused(why),
                    HostClientEvent::HostError { message, .. } => return Seen::Error(message),
                    HostClientEvent::Disconnected { session_id, reason }
                        if self.client.is_current_session(session_id) => {
                            eprintln!("Test desktop disconnected: {reason}");
                            return Seen::Ended;
                        }
                    _ => {}
                }
            }
        })
        .await
        .expect("an answer")
    }
}

fn automatic() -> Opening {
    Opening { explicit: false, ..Default::default() }
}

/// Speaks only the code protocol, so a test can decide what the Host does.
struct Peer {
    endpoint: Endpoint,
    key: SecretKey,
    finished: Arc<AtomicUsize>,
}

enum Reply {
    Accept,
    /// Before the Host looks at the code.
    RefuseEarly(Reason),
    Refuse(Reason),
    Silence,
    /// Closes as soon as it has the first message.
    Hangup,
    /// The first result is lost, and a repeated attempt is refused.
    LoseThenRefuse(Reason),
}

impl Peer {
    async fn start(alpn: &[u8], relay: Option<RelayUrl>, code: &'static str, purpose: Purpose, reply: Reply) -> Self {
        let key = SecretKey::generate();
        let mode = relay.map_or(RelayMode::Disabled, |url| RelayMode::custom([url]));
        let builder = Endpoint::builder(presets::Minimal)
            .secret_key(key.clone())
            .alpns(vec![alpn.to_vec()]);
        let endpoint = deskpane_iroh::confine(builder, mode, 0).unwrap().bind().await.unwrap();
        let finished = Arc::new(AtomicUsize::new(0));
        let (host, count, reply) = (endpoint.clone(), finished.clone(), Arc::new(reply));
        let kept = Arc::new(parking_lot::Mutex::new(None));
        tokio::spawn(async move {
            while let Some(incoming) = host.accept().await {
                let (host, count, reply) = (host.clone(), count.clone(), reply.clone());
                let kept = kept.clone();
                tokio::spawn(async move {
                    let Ok(connection) = incoming.await else { return };
                    let Ok((mut send, mut recv)) = connection.accept_bi().await else { return };
                    let mut exporter = Bytes([0; 32]);
                    connection.export_keying_material(&mut exporter.0, EXPORTER_LABEL, b"").unwrap();
                    let bound = Bound::new(host.id(), connection.remote_id(), exporter);
                    let Some(start) = read(&mut recv).await else { return };
                    if let Reply::RefuseEarly(reason) = &*reply {
                        write(&mut send, &Message::CodeError { reason: *reason }).await.unwrap();
                        connection.closed().await;
                        return;
                    }
                    if let Reply::Hangup = &*reply {
                        return connection.close(0u32.into(), b"");
                    }
                    let asked = Asked::parse(bound, start).unwrap();
                    let code = Code::parse(code).unwrap();
                    let retry = asked.retry_key().is_some();
                    let answer = match retry {
                        true => asked.answer_retry(kept.lock().as_ref()).ok(),
                        false => asked.answer(Some((&code, purpose))).ok(),
                    };
                    let Some((proof, answer)) = answer else { return };
                    write(&mut send, &answer).await.unwrap();
                    let Some(finish) = read(&mut recv).await else { return };
                    count.fetch_add(1, Ordering::SeqCst);
                    let admission = proof.verify(finish).unwrap();
                    let message = match &*reply {
                        Reply::Accept => Message::CodeResult {
                            host_id: "peer".into(),
                            host_name: "Peer".into(),
                            token: deskpane_protocol::code::Token("token".into()),
                        },
                        Reply::Refuse(reason) => Message::CodeError { reason: *reason },
                        Reply::RefuseEarly(_) | Reply::Hangup => unreachable!(),
                        Reply::LoseThenRefuse(reason) if retry => {
                            Message::CodeError { reason: *reason }
                        }
                        Reply::LoseThenRefuse(_) => {
                            *kept.lock() = Some(admission.keep(code));
                            connection.close(0u32.into(), b"");
                            return;
                        }
                        Reply::Silence => {
                            connection.close(0u32.into(), b"");
                            return;
                        }
                    };
                    write(&mut send, &message).await.unwrap();
                    connection.closed().await;
                });
            }
        });
        Self { endpoint, key, finished }
    }

    fn nearby(&self) -> Way {
        let addr = EndpointAddr::new(self.endpoint.id())
            .with_ip_addr(self.endpoint.bound_sockets()[0]);
        Way::Nearby(format!("{PREFIX}{}", EndpointTicket::new(addr)))
    }

    fn finished(&self) -> usize {
        self.finished.load(Ordering::SeqCst)
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_temporary_code_leaves_nothing_on_disk_and_opens_the_desktop() {
    let (host, app) = (Host::start("Office").await, App::new());
    let code = host.code(Purpose::Temporary).await;
    let granted = app.enter(host.way(), &code.to_lowercase()).await.unwrap();
    assert!(granted.record.host_id.starts_with(VISIT));
    assert_eq!(granted.record.host_name, "Office");
    // Not even the identity for paired Hosts was needed.
    assert_eq!(app.files(), Vec::<String>::new());
    assert!(host.paired().await.is_empty());

    let desk = Desk::new(granted.visit.clone().unwrap());
    let open = async |opening| desk.open(&granted.record, opening).await;
    let connected = Seen::Connected("Office".into());
    assert_eq!(open(Opening::default()).await, connected);
    // Disconnecting keeps the right to come back.
    desk.client.disconnect();
    host.free().await;
    assert_eq!(open(automatic()).await, connected);
    // Ending the visit does not.
    desk.client.end_visit_on_disconnect();
    desk.client.disconnect();
    host.free().await;
    assert_eq!(open(Opening::default()).await, Seen::Refused(Refusal::VisitOver));
    assert_eq!(app.files(), Vec::<String>::new());
    assert!(matches!(app.enter(host.way(), &code).await, Err(Failure::CodeUsed)));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_visit_without_a_connection_can_be_ended() {
    let (host, app) = (Host::start("Office").await, App::new());
    let code = host.code(Purpose::Temporary).await;
    let granted = app.enter(host.way(), &code).await.unwrap();
    assert_eq!(host.rt.state.lock().await.temporary.len(), 1);
    let visit: Arc<dyn HostTransport> = Arc::new(granted.visit.unwrap());
    HostSessionClient::end_absent_visit(granted.record, visit);
    timeout(Duration::from_secs(5), async {
        while !host.rt.state.lock().await.temporary.is_empty() {
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the Host forgot the visit");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_long_term_code_uses_the_device_key_and_waits_to_be_saved() {
    let (host, app) = (Host::start("Office").await, App::new());
    let code = host.code(Purpose::LongTerm).await;
    let granted = app.enter(host.way(), &code).await.unwrap();
    assert!(granted.visit.is_none() && granted.record.host_id.starts_with(PREFIX));
    let device = load_secret(&app.dir.path().join("client_iroh.key")).unwrap();
    let paired = host.paired().await;
    assert_eq!(paired, [(deskpane_iroh::device_id(device.public()), granted.record.auth_token.clone())]);
    // Only saving the pairing completes the attempt.
    let [entry] = &app.codes.pending.list()[..] else { panic!() };
    assert_eq!(entry.attempt, granted.attempt);
    let text = std::fs::read_to_string(app.dir.path().join("client_pending.json")).unwrap();
    assert!(!text.contains(&granted.record.auth_token) && !text.contains(&code));
    let desk = app.desk();
    let seen = desk.open(&granted.record, Opening::default()).await;
    assert_eq!(seen, Seen::Connected("Office".into()));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_restart_repeats_only_its_own_attempt_and_touches_no_other_pairing() {
    let (a, b, mut app) = (Host::start("A").await, Host::start("B").await, App::new());
    let first = app.enter(a.way(), &a.code(Purpose::LongTerm).await).await.unwrap();
    app.codes.pending.remove(&first.attempt).unwrap();
    let (key, at_a) = (app.key(), a.paired().await);

    // B never got the proof. The code stays unused.
    app.restart(Some(Cut::BeforeFinish));
    let code = b.code(Purpose::LongTerm).await;
    assert!(matches!(app.enter(b.way(), &code).await, Err(Failure::Unfinished(_))));
    app.restart(None);
    let entry = app.codes.pending.list().remove(0);
    assert!(matches!(app.retry(entry.clone(), &code).await, Err(Failure::RetryUnknown)));
    assert!(app.codes.pending.list().is_empty() && b.paired().await.is_empty());

    // B accepted, but the result was lost.
    app.restart(Some(Cut::BeforeResult));
    assert!(matches!(app.enter(b.way(), &code).await, Err(Failure::Unfinished(_))));
    let at_b = b.paired().await;
    assert_eq!(at_b.len(), 1);
    app.restart(None);
    let entry = app.codes.pending.list().remove(0);
    // A new code does not belong to this attempt and is not used up.
    let other = b.code(Purpose::LongTerm).await;
    assert!(matches!(app.retry(entry.clone(), &other).await, Err(Failure::WrongRetryCode)));
    assert_eq!(app.codes.pending.list(), [entry.clone()]);
    // The normal form never repeats an attempt. It says that the code is used.
    let used = app.enter(b.way(), &code).await;
    assert!(matches!(used, Err(Failure::CodeUsed | Failure::WrongCode)), "{used:?}");
    let repeated = app.retry(entry, &code).await.unwrap();
    assert_eq!(repeated.record.auth_token, at_b[0].1);
    assert_eq!(b.paired().await, at_b);
    app.codes.pending.remove(&repeated.attempt).unwrap();

    assert_eq!(app.key(), key);
    assert_eq!(a.paired().await, at_a);
    let desk = app.desk();
    let seen = desk.open(&first.record, automatic()).await;
    assert_eq!(seen, Seen::Connected("A".into()));
    assert_eq!(app.files(), ["client_iroh.key", "client_pending.json.lock"]);
    // The other code still works.
    app.enter(b.way(), &other).await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn two_attempts_at_one_host_stay_apart() {
    let (host, mut app) = (Host::start("Office").await, App::new());
    // Both were accepted. Only the second result is still valid.
    app.restart(Some(Cut::BeforeResult));
    let codes = [host.code(Purpose::LongTerm).await];
    assert!(app.enter(host.way(), &codes[0]).await.is_err());
    let second = host.code(Purpose::LongTerm).await;
    assert!(app.enter(host.way(), &second).await.is_err());
    app.restart(None);
    let list = app.codes.pending.list();
    let [newer, older] = &list[..] else { panic!() };
    assert_eq!(newer.place.identity(), older.place.identity());
    let old = app.retry(older.clone(), &codes[0]).await;
    assert!(matches!(old, Err(Failure::RetryUnknown)));
    assert_eq!(app.codes.pending.list(), [newer.clone()]);
    let granted = app.retry(newer.clone(), &second).await.unwrap();
    assert_eq!(host.paired().await[0].1, granted.record.auth_token);
    app.codes.pending.remove(&granted.attempt).unwrap();

    // Only the first was accepted. Losing the second does not lose it.
    let third = host.code(Purpose::LongTerm).await;
    app.restart(Some(Cut::BeforeResult));
    assert!(app.enter(host.way(), &third).await.is_err());
    let fourth = host.code(Purpose::LongTerm).await;
    app.restart(Some(Cut::BeforeFinish));
    assert!(app.enter(host.way(), &fourth).await.is_err());
    app.restart(None);
    let list = app.codes.pending.list();
    let [newer, older] = &list[..] else { panic!() };
    let lost = app.retry(newer.clone(), &fourth).await;
    assert!(matches!(lost, Err(Failure::RetryUnknown)));
    assert_eq!(app.codes.pending.list(), [older.clone()]);
    let granted = app.retry(older.clone(), &third).await.unwrap();
    assert_eq!(host.paired().await[0].1, granted.record.auth_token);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_open_app_fetches_a_lost_result_by_itself() {
    let (host, mut app) = (Host::start("Office").await, App::new());
    app.restart(Some(Cut::LostResult));
    for purpose in [Purpose::Temporary, Purpose::LongTerm] {
        let code = host.code(purpose).await;
        let granted = app.enter(host.way(), &code).await.unwrap();
        assert_eq!(granted.visit.is_some(), purpose == Purpose::Temporary);
    }
    assert_eq!(host.paired().await.len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refusal_after_the_proof_deletes_the_entry_and_a_lost_answer_keeps_it() {
    let app = App::new();
    let host = |reply| Peer::start(ALPN, None, "K7Q-2MX", Purpose::LongTerm, reply);
    let refusing = host(Reply::Refuse(Reason::Refused)).await;
    let refused = app.enter(refusing.nearby(), "K7Q2MX").await;
    assert!(matches!(refused, Err(Failure::NotCompleted)), "{refused:?}");
    assert_eq!((refusing.finished(), app.codes.pending.list().len()), (1, 0));

    let silent = host(Reply::Silence).await;
    let mut cut = App::new();
    cut.restart(Some(Cut::BeforeResult));
    let lost = cut.enter(silent.nearby(), "K7Q2MX").await;
    assert!(matches!(lost, Err(Failure::Unfinished(_))), "{lost:?}");
    let entry = cut.codes.pending.list().remove(0);
    // A Host that is away gives no final answer.
    silent.endpoint.close().await;
    cut.restart(None);
    let away = cut.retry(entry.clone(), "K7Q2MX").await;
    assert!(matches!(away, Err(Failure::NoAnswer)), "{away:?}");
    assert_eq!(cut.codes.pending.list(), [entry]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refusal_that_follows_a_lost_result_is_final() {
    for purpose in [Purpose::Temporary, Purpose::LongTerm] {
        for reason in [Reason::Refused, Reason::CodeUsed, Reason::RetryUnknown] {
            let app = App::new();
            let mut elsewhere = App::new();
            elsewhere.restart(Some(Cut::BeforeResult));
            let silent = Peer::start(ALPN, None, "K7Q-2MX", Purpose::LongTerm, Reply::Silence).await;
            assert!(elsewhere.enter(silent.nearby(), "K7Q2MX").await.is_err());
            let other = elsewhere.codes.pending.list().remove(0);
            app.codes.pending.add(other.clone()).unwrap();

            let reply = Reply::LoseThenRefuse(reason);
            let host = Peer::start(ALPN, None, "K7Q-2MX", purpose, reply).await;
            let refused = app.enter(host.nearby(), "K7Q2MX").await;
            match reason {
                Reason::Refused => assert!(matches!(refused, Err(Failure::NotCompleted)), "{refused:?}"),
                Reason::CodeUsed => assert!(matches!(refused, Err(Failure::CodeUsed)), "{refused:?}"),
                _ => assert!(matches!(refused, Err(Failure::RetryUnknown)), "{refused:?}"),
            }
            assert_eq!(host.finished(), 2, "asked more than once");
            assert_eq!(app.codes.pending.list(), [other]);
        }
    }
    // Busy only means that the Host cannot tell yet.
    let app = App::new();
    let reply = Reply::LoseThenRefuse(Reason::Busy);
    let host = Peer::start(ALPN, None, "K7Q-2MX", Purpose::LongTerm, reply).await;
    let busy = app.enter(host.nearby(), "K7Q2MX").await;
    assert!(matches!(busy, Err(Failure::Unfinished(_))), "{busy:?}");
    assert_eq!((host.finished(), app.codes.pending.list().len()), (1 + REPEAT.len(), 1));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_host_in_the_lan_is_reached_only_over_ipv4() {
    let app = App::new();
    let host = Peer::start(ALPN, None, "K7Q-2MX", Purpose::Temporary, Reply::Accept).await;
    let ipv4 = host.endpoint.bound_sockets()[0];
    let ipv6: SocketAddr = "[::1]:39450".parse().unwrap();
    let relay: RelayUrl = "https://relay.invalid".parse().unwrap();
    let only_ipv6 = EndpointAddr::new(host.endpoint.id()).with_ip_addr(ipv6).with_relay_url(relay);
    let all = only_ipv6.clone().with_ip_addr(ipv4);
    let nearby = |addr| Way::Nearby(format!("{PREFIX}{}", EndpointTicket::new(addr)));

    let granted = app.enter(nearby(all), "K7Q2MX").await.unwrap();
    let used = parse_ticket(granted.record.address.strip_prefix(PREFIX).unwrap()).unwrap();
    assert_eq!(used.addrs.len(), 1);
    assert_eq!(used.ip_addrs().collect::<Vec<_>>(), [&ipv4]);

    // The text is about the network, not about the code.
    let away = app.enter(nearby(only_ipv6), "K7Q2MX").await;
    assert!(matches!(&away, Err(Failure::Other(text)) if text == tr::lan_only()), "{away:?}");
    assert_eq!(host.finished(), 1);

    // A manual address has the same limit in the LAN, but may also be elsewhere.
    for (ip, local) in [("127.0.0.1", true), ("::1", false), ("100.64.0.20", false)] {
        let way = Way::Address { host: ip.into(), port: 39450 };
        let route = SocketAddr::new(ip.parse().unwrap(), 39450);
        let mut addr = EndpointAddr::new(host.endpoint.id()).with_ip_addr(route);
        let visit = IrohTransport::visit(SecretKey::generate());
        let (_endpoint, lan) = reach(&way, &visit, &mut addr).await.unwrap();
        assert_eq!((lan, addr.ip_addrs().collect::<Vec<_>>()), (local, vec![&route]), "{ip}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn only_a_failed_proof_calls_the_code_wrong() {
    let app = App::new();
    // Before KE2 the Host has not looked at the code. After the proof, it
    // knows that the code is right.
    for (reply, code, expected, finished) in [
        (Reply::RefuseEarly(Reason::Refused), "K7Q2MX", "NotAdmitted", 0),
        (Reply::RefuseEarly(Reason::Busy), "K7Q2MX", "Busy", 0),
        (Reply::Accept, "K7Q2MY", "WrongCode", 0),
        (Reply::Refuse(Reason::Busy), "K7Q2MX", "Full", 1),
        (Reply::Refuse(Reason::Refused), "K7Q2MX", "NotCompleted", 1),
        (Reply::Refuse(Reason::CodeUsed), "K7Q2MX", "CodeUsed", 1),
    ] {
        let host = Peer::start(ALPN, None, "K7Q-2MX", Purpose::LongTerm, reply).await;
        let failure = app.enter(host.nearby(), code).await.unwrap_err();
        assert_eq!((format!("{failure:?}").as_str(), host.finished()), (expected, finished));
        assert_eq!(app.codes.pending.list(), []);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_number_is_looked_up_again_after_the_host_did_not_admit_it() {
    let (_relay, url) = relay().await;
    let reply = Reply::RefuseEarly(Reason::Refused);
    let host = Peer::start(ALPN, Some(url.clone()), "K7Q2MX", Purpose::LongTerm, reply).await;
    host.endpoint.online().await;
    let named = url.to_string().replacen("http:", "https:", 1);
    let body = format!(r#"{{"record":"{}"}}"#, record(&host.key, 1, &named));
    let (base, asked) = serve(http(200, "", &body)).await;
    let mut app = App::new();
    app.codes.directory = Arc::new(Directory::new(&base));
    for count in [1, 2] {
        let way = Way::Number(Number::parse("482 913 053").unwrap());
        let refused = app.enter(way, "K7Q2MX").await;
        assert!(matches!(refused, Err(Failure::NotAdmitted)), "{refused:?}");
        assert_eq!(asked.load(Ordering::SeqCst), count);
    }
}

/// Answers the question for the key of a Host once, as a Host with TLS does.
async fn location(ip: &str, answer: String) -> (u16, tokio::task::JoinHandle<()>) {
    let dir = tempfile::tempdir().unwrap();
    let identity = HostStore::new(dir.path()).unwrap().load_or_generate_tls("Host").unwrap();
    let acceptor = deskpane_host::server::build_tls_acceptor(&identity).unwrap();
    let socket = tokio::net::TcpListener::bind((ip, 0)).await.unwrap();
    let port = socket.local_addr().unwrap().port();
    let task = tokio::spawn(async move {
        let mut stream = acceptor.accept(socket.accept().await.unwrap().0).await.unwrap();
        let mut frame = vec![0; stream.read_u32().await.unwrap() as usize];
        stream.read_exact(&mut frame).await.unwrap();
        stream.write_u32(answer.len() as u32).await.unwrap();
        stream.write_all(answer.as_bytes()).await.unwrap();
        stream.flush().await.unwrap();
    });
    (port, task)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_silent_udp_port_is_named_and_not_explained() {
    // Taken, but nobody answers there.
    let silent = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let udp = silent.local_addr().unwrap().port();
    let key = SecretKey::generate().public();
    let answer = format!(r#"{{"version":1,"type":"location","payload":{{"key":"{key}","port":{udp}}}}}"#);
    let (port, _task) = location("127.0.0.1", answer).await;
    let way = Way::Address { host: "127.0.0.1".into(), port };
    let mut app = App::new();
    app.codes.direct = Duration::from_secs(1);
    let result = app.enter(way, "K7Q2MX").await;
    assert!(matches!(result, Err(Failure::UdpSilent(port)) if port == udp), "{result:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_address_outside_the_lan_needs_a_pass() {
    // The test counts only 127.0.0.1 as the LAN.
    let host = Peer::start(ALPN, None, "K7Q-2MX", Purpose::LongTerm, Reply::Accept).await;
    let key = host.endpoint.id();
    let port = host.endpoint.bound_sockets()[0].port();
    let answer = format!(r#"{{"version":1,"type":"location","payload":{{"key":"{key}","port":{port}}}}}"#);
    let (port, _task) = location("::1", answer).await;
    let way = Way::Address { host: "::1".into(), port };
    let result = App::new().enter(way, "K7Q2MX").await;
    assert!(matches!(result, Err(Failure::Busy)), "{result:?}");
    assert_eq!(host.finished(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_false_host_in_the_lan_learns_nothing() {
    let app = App::new();
    let fake = Peer::start(ALPN, None, "AAA-AAA", Purpose::LongTerm, Reply::Accept).await;
    let result = app.enter(fake.nearby(), "K7Q-2MX").await;
    assert!(matches!(result, Err(Failure::WrongCode)), "{result:?}");
    assert_eq!(fake.finished(), 0);
    assert_eq!(app.files(), Vec::<String>::new());
}

#[tokio::test(flavor = "multi_thread")]
async fn six_digits_never_enter_the_new_exchange() {
    let (host, app) = (Host::start("Office").await, App::new());
    for code in ["123456", "123 456", "123-456"] {
        assert!(matches!(app.enter(host.way(), code).await, Err(Failure::WrongCode)));
    }
    assert!(matches!(app.enter(host.way(), "K7Q2MX").await, Err(Failure::WrongCode)));
}

#[tokio::test(flavor = "multi_thread")]
async fn old_hosts_are_recognized_without_sending_them_the_code() {
    let app = App::new();
    let old = Peer::start(deskpane_iroh::ALPN, None, "K7Q2MX", Purpose::LongTerm, Reply::Accept).await;
    let result = app.enter(old.nearby(), "K7Q2MX").await;
    assert!(matches!(result, Err(Failure::OldHost)), "{result:?}");

    // Over TLS an old Host does not know the question for its key.
    let dir = tempfile::tempdir().unwrap();
    let identity = HostStore::new(dir.path()).unwrap().load_or_generate_tls("Old").unwrap();
    let acceptor = deskpane_host::server::build_tls_acceptor(&identity).unwrap();
    let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = socket.local_addr().unwrap().port();
    let seen = tokio::spawn(async move {
        let mut stream = acceptor.accept(socket.accept().await.unwrap().0).await.unwrap();
        let mut frame = vec![0; stream.read_u32().await.unwrap() as usize];
        stream.read_exact(&mut frame).await.unwrap();
        let error = br#"{"version":1,"type":"error","payload":{"code":"invalid_message","message":"invalid","fatal":true}}"#;
        stream.write_u32(error.len() as u32).await.unwrap();
        stream.write_all(error).await.unwrap();
        stream.flush().await.unwrap();
        // Nothing may follow the question.
        let rest = stream.read_to_end(&mut Vec::new()).await.unwrap_or(0);
        (String::from_utf8(frame).unwrap(), rest)
    });
    let way = Way::Address { host: "127.0.0.1".into(), port };
    assert!(matches!(app.enter(way, "K7Q2MX").await, Err(Failure::OldHost)));
    let (question, rest) = seen.await.unwrap();
    assert!(question.contains("locate") && !question.contains("K7Q2MX") && rest == 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_address_without_quic_or_without_a_host_is_told_apart() {
    let app = App::new();
    let host = Host::without_quic("Office").await;
    // An older Host without QUIC cannot go on over TLS.
    let answer = r#"{"version":1,"type":"location","payload":{}}"#;
    let (port, _task) = location("127.0.0.1", answer.into()).await;
    let way = Way::Address { host: "127.0.0.1".into(), port };
    assert!(matches!(app.enter(way, "K7Q2MX").await, Err(Failure::NoEndpoint)));
    // Access is off, so the Host closes without an answer.
    host.rt.set_control_enabled(false).await.unwrap();
    assert!(matches!(app.enter(host.way(), "K7Q2MX").await, Err(Failure::NoAnswer)));
    let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let way = Way::Address { host: "127.0.0.1".into(), port: free };
    assert!(matches!(app.enter(way, "K7Q2MX").await, Err(Failure::AddressUnreachable)));
}

/// A Host that answers every Hello for its desktop in the same way: with this
/// message, or by giving the desktop to a paired device in the middle. It also
/// tells what the Hello said.
async fn desktop(
    answer: Option<&'static str>,
) -> (Endpoint, PairedHostRecord, async_channel::Receiver<serde_json::Value>) {
    use deskpane_protocol::framing::write_message;
    use deskpane_protocol::{ErrorCode, ErrorMessage, MessageBody, WireMessage};
    let builder = Endpoint::builder(presets::Minimal)
        .secret_key(SecretKey::generate())
        .alpns(vec![deskpane_iroh::ALPN_V2.to_vec()]);
    let endpoint = deskpane_iroh::confine(builder, RelayMode::Disabled, 0).unwrap().bind().await.unwrap();
    let host = endpoint.clone();
    let (said, hellos) = async_channel::unbounded();
    tokio::spawn(async move {
        while let Some(incoming) = host.accept().await {
            let connection = incoming.await.unwrap();
            let (mut send, mut recv) = connection.accept_bi().await.unwrap();
            let mut hello = vec![0; recv.read_u32().await.unwrap() as usize];
            recv.read_exact(&mut hello).await.unwrap();
            let _ = said.try_send(serde_json::from_slice(&hello).unwrap());
            let Some(message) = answer else {
                connection.close(0u32.into(), b"taken_over");
                continue;
            };
            let error = MessageBody::Error(ErrorMessage {
                code: ErrorCode::Unauthorized,
                message: message.into(),
                fatal: true,
            });
            write_message(&mut send, &WireMessage::v1(error)).await.unwrap();
            connection.closed().await;
        }
    });
    let id = endpoint.id();
    let addr = EndpointAddr::new(id).with_ip_addr(endpoint.bound_sockets()[0]);
    let record = PairedHostRecord {
        host_id: format!("{VISIT}{id}-00"),
        host_name: "Office".into(),
        address: format!("{PREFIX}{}", EndpointTicket::new(addr)),
        port: 0,
        cert_fingerprint: id.to_string(),
        auth_token: "token".into(),
        clipboard_enabled: false,
        selected_display_id: None,
        client_id: None,
        wake_interfaces: Vec::new(),
        power_capable: None,
    };
    (endpoint, record, hellos)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_visit_ends_only_when_the_host_no_longer_knows_it() {
    let refused = tr::peer_message("deskpane:system_sharing_required").to_owned();
    for (answer, why) in [
        (None, Refusal::TakenOver),
        (Some("deskpane:invalid_token"), Refusal::VisitOver),
        (Some("deskpane:system_sharing_required"), Refusal::NotShared(refused)),
        (Some("something new"), Refusal::NotShared("something new".into())),
    ] {
        let (_host, record, _) = desktop(answer).await;
        let desk = Desk::new(IrohTransport::visit(SecretKey::generate()));
        assert_eq!(desk.open(&record, Opening::default()).await, Seen::Refused(why));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn only_a_click_asks_the_host_for_a_takeover() {
    let (_host, record, hellos) = desktop(None).await;
    let desk = Desk::new(IrohTransport::visit(SecretKey::generate()));
    let take = Opening { take_over: true, ..Default::default() };
    let automatic_take = Opening { take_over: true, ..automatic() };
    let yes = Some(serde_json::Value::Bool(true));
    for (opening, by_itself, takes) in [
        (Opening::default(), None, None),
        (automatic(), yes.clone(), None),
        (automatic_take, yes.clone(), None),
        (take, None, yes.clone()),
    ] {
        assert_eq!(desk.open(&record, opening).await, Seen::Refused(Refusal::TakenOver));
        let hello = hellos.try_recv().unwrap();
        assert_eq!(hello["type"], "hello");
        let payload = &hello["payload"];
        assert_eq!(payload.get("automatic").cloned(), by_itself, "{payload}");
        assert_eq!(payload.get("take_over").cloned(), takes, "{payload}");
        assert_eq!(payload["capabilities"].get("guest_takeover").cloned(), yes);
        assert!(hellos.try_recv().is_err(), "one Hello for each opening");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_ended_session_keeps_its_endpoint_only_until_it_is_released() {
    let (_host, record, _) = desktop(None).await;
    let visit: Arc<dyn HostTransport> = Arc::new(IrohTransport::visit(SecretKey::generate()));
    let held = Arc::downgrade(&visit);
    let desk = Desk::new(IrohTransport::visit(SecretKey::generate()));
    let opening = Opening { transport: Some(visit), ..Default::default() };
    assert_eq!(desk.open(&record, opening).await, Seen::Refused(Refusal::TakenOver));
    assert_eq!(desk.next().await, Seen::Ended);
    desk.client.release("visit:another");
    assert!(held.upgrade().is_some());
    desk.client.release(&record.host_id);
    timeout(Duration::from_secs(5), async {
        while held.upgrade().is_some() {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("nothing holds the endpoint of the visit");
}

pub(crate) async fn relay() -> (iroh_relay::server::Server, RelayUrl) {
    use iroh_relay::server::{RelayConfig, Server, ServerConfig};
    let mut config = ServerConfig::default();
    config.relay = Some(RelayConfig::new(([127, 0, 0, 1], 0)));
    let server = Server::spawn(config).await.unwrap();
    let url = format!("http://{}", server.http_addr().unwrap()).parse().unwrap();
    (server, url)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_short_code_preview_uses_the_saved_relay_without_a_desktop() {
    use crate::transport::{presence, snapshot};
    let (_relay, url) = relay().await;
    let desktop = Arc::new(MockDesktopBackend::default());
    let samples = Arc::new(AtomicUsize::new(0));
    let count = samples.clone();
    *desktop.preview.lock().unwrap() = Some(Box::new(move || {
        count.fetch_add(1, Ordering::SeqCst);
        Ok(deskpane_host::preview::frost_bgra(128, 80, 512, &[100; 128 * 80 * 4]).unwrap())
    }));
    let mut host = Host::prepare("Office", |rt| rt.desktop = desktop.clone()).await;
    host.use_relay(&url).await;
    let mut app = App::new();
    let code = host.code(Purpose::LongTerm).await;
    let granted = app.enter(host.way(), &code).await.unwrap();
    // Leave only the same relay route a number supplies. The new process
    // has neither a cached direct address nor a directory to ask.
    let mut saved = granted.record;
    let address = EndpointAddr::new(host.key().public()).with_relay_url(url);
    saved.address = format!("{PREFIX}{}", EndpointTicket::new(address));
    app.restart(None);
    let target = presence::Target { host: saved.clone(), hint: None };
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    presence::check(vec![target], move |_, reach| tx.send(reach).unwrap()).await;
    assert_eq!(rx.recv().await, Some(presence::Reach::Online));
    snapshot::fetch(Arc::new(app.codes.device.clone()), saved, "client".into(), "Client".into())
        .await.unwrap();
    assert_eq!(samples.load(Ordering::SeqCst), 1);
    assert!(host.rt.active_session_client_id.lock().await.is_none());
    assert_eq!(desktop.wakes(), 0);
    assert!(desktop.recorded_inputs().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_number_leads_through_the_directory_and_its_relay() {
    let (_relay, url) = relay().await;
    let host = Peer::start(ALPN, Some(url.clone()), "K7Q-2MX", Purpose::LongTerm, Reply::Accept).await;
    host.endpoint.online().await;
    // A directory names only encrypted relays. Tests read this as the local one.
    let named = url.to_string().replacen("http:", "https:", 1);
    let body = format!(r#"{{"record":"{}"}}"#, record(&host.key, 1, &named));
    let (base, asked) = serve(http(200, "", &body)).await;
    let mut app = App::new();
    app.codes.directory = Arc::new(Directory::new(&base));
    let number = Number::parse("482 913-053").unwrap();
    // A wrong code does not ask the directory again.
    let wrong = app.enter(Way::Number(number), "K7Q2MY").await;
    assert!(matches!(wrong, Err(Failure::WrongCode)), "{wrong:?}");
    let granted = app.enter(Way::Number(number), "k7q 2mx").await.unwrap();
    assert_eq!(asked.load(Ordering::SeqCst), 1);
    assert_eq!(granted.record.cert_fingerprint, host.endpoint.id().to_string());
    let ticket = granted.record.address.strip_prefix(PREFIX).unwrap();
    assert_eq!(parse_ticket(ticket).unwrap().relay_urls().collect::<Vec<_>>(), [&url]);

    let (base, _) = serve(http(404, "", r#"{"error":"not_found"}"#)).await;
    app.codes.directory = Arc::new(Directory::new(&base));
    let unknown = app.enter(Way::Number(number), "K7Q2MX").await;
    assert!(matches!(unknown, Err(Failure::NumberUnknown)), "{unknown:?}");
    app.codes.directory = Arc::new(Directory::new("off"));
    let offline = app.enter(Way::Number(number), "K7Q2MX").await;
    assert!(matches!(offline, Err(Failure::DirectoryUnavailable)));
}

/// Signs a record as the Host does and sends it to the Worker.
async fn report(port: u16, key: &SecretKey, operation: u8, relay: &str) -> serde_json::Value {
    let body = format!(r#"{{"record":"{}"}}"#, record(key, operation, relay));
    let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let head = format!(
        "PUT /v1/host HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\
         Content-Type: application/json\r\nContent-Length: {}\r\n\r\n",
        body.len()
    );
    stream.write_all((head + &body).as_bytes()).await.unwrap();
    let mut answer = String::new();
    stream.read_to_string(&mut answer).await.unwrap();
    assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
    let json = &answer[answer.find('{').unwrap()..=answer.rfind('}').unwrap()];
    serde_json::from_str(json).unwrap()
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires deploy/directory in local Miniflare, see its client-loopback.mjs"]
async fn a_local_directory_leads_to_hosts_by_number_and_by_key() {
    let port: u16 = std::env::var("DESKPANE_DIRECTORY_TEST_PORT").unwrap().parse().unwrap();
    let directory = || Arc::new(Directory::new(&format!("http://127.0.0.1:{port}")));
    let (_relay, url) = relay().await;
    let named = url.to_string().replacen("http:", "https:", 1);
    let host = Peer::start(ALPN, Some(url.clone()), "K7Q2MX", Purpose::LongTerm, Reply::Accept).await;
    host.endpoint.online().await;
    let number = |answer: serde_json::Value| Number::parse(answer["number"].as_str().unwrap()).unwrap();
    let first = number(report(port, &host.key, 1, &named).await);
    let mut app = App::new();
    app.codes.directory = directory();
    let wrong = app.enter(Way::Number(first), "K7Q2MY").await;
    assert!(matches!(wrong, Err(Failure::WrongCode)), "{wrong:?}");
    let granted = app.enter(Way::Number(first), "K7Q-2MX").await.unwrap();
    assert_eq!(granted.record.cert_fingerprint, host.endpoint.id().to_string());

    // The Host changes its number. The old one leads nowhere.
    let second = number(report(port, &host.key, 2, &named).await);
    assert_ne!(first.digits(), second.digits());
    app.codes.directory = directory();
    let gone = app.enter(Way::Number(first), "K7Q2MX").await;
    assert!(matches!(gone, Err(Failure::NumberUnknown)), "{gone:?}");
    app.enter(Way::Number(second), "K7Q2MX").await.unwrap();

    // A paired Host whose saved address no longer works.
    let (paired, key, answer) = sessions(url.clone()).await;
    paired.online().await;
    report(port, &key, 1, &named).await;
    let known = directory();
    let learned = known.learned();
    let saved = moved(paired.id());
    let open = async || {
        let device = app.codes.device.clone().with_directory(known.clone());
        session("desktop", &saved, device).await
    };
    // The Host is found there, but its relay is saved only with a session.
    assert!(!open().await);
    assert_eq!(known.route(paired.id()), Some(url.clone()));
    *answer.lock() = Session::Accept;
    assert!(learned.is_empty() && open().await);
    let route = timeout(Duration::from_secs(10), learned.recv()).await;
    assert_eq!(route.unwrap().unwrap(), (paired.id(), url.clone()));
    assert!(open().await);
    sleep(Duration::from_millis(100)).await;
    assert!(learned.is_empty(), "saved once");

    // Without a report nobody finds it, by number or by key.
    let id = host.endpoint.id();
    let found = directory().key(id).await;
    assert!(matches!(&found, Lookup::Found(addr) if addr.id == id), "{found:?}");
    report(port, &host.key, 3, "").await;
    app.codes.directory = directory();
    let gone = app.enter(Way::Number(second), "K7Q2MX").await;
    assert!(matches!(gone, Err(Failure::NumberUnknown)), "{gone:?}");
    assert_eq!(directory().key(id).await, Lookup::NotFound);

    // Its own limit names the rest of the minute. The Worker's clock stands
    // still, and without the header the pause would be 60 seconds.
    let pause: u64 = std::env::var("DESKPANE_DIRECTORY_TEST_PAUSE").unwrap().parse().unwrap();
    for asked in 0.. {
        assert!(asked < 40, "the directory limits lookups");
        match directory().number(&second).await {
            Lookup::NotFound => {}
            Lookup::Limited(wait) => {
                assert_eq!(wait, Duration::from_secs(pause));
                break;
            }
            other => panic!("{other:?}"),
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_tls_paired_owner_can_take_over_a_quic_visit() {
    let mut host = Host::without_quic("Office").await;
    let code = host.code(Purpose::LongTerm).await;
    let (paired, owner, _files) = pair(host.way(), &code).await;
    assert!(paired.host_id.starts_with("tls:"));

    // QUIC is available to the visitor, but the owner still has a TLS record.
    let quic = IrohServer::start_with_options(host.rt.clone(), 0, true).await;
    host.quic = Some(quic.unwrap().unwrap());
    let visitor = visiting(&host).await;
    let take = Opening { take_over: true, ..Default::default() };
    assert_eq!(owner.open(&paired, take).await, Seen::Connected("Office".into()));
    assert_eq!(visitor.next().await, Seen::Refused(Refusal::TakenOver));
}

#[tokio::test(flavor = "multi_thread")]
async fn only_a_click_takes_over_from_a_visitor() {
    let (host, visitor, owner) = (Host::start("Office").await, App::new(), App::new());
    let paired = owner.enter(host.way(), &host.code(Purpose::LongTerm).await).await.unwrap();
    let visit = visitor.enter(host.way(), &host.code(Purpose::Temporary).await).await.unwrap();
    let guest = Desk::new(visit.visit.clone().unwrap());
    let connected = Seen::Connected("Office".into());
    assert_eq!(guest.open(&visit.record, Opening::default()).await, connected);

    let desk = owner.desk();
    // Opening and reconnecting only tell who is there.
    for opening in [Opening::default(), automatic(), Opening { take_over: true, ..automatic() }] {
        let seen = desk.open(&paired.record, opening).await;
        assert!(matches!(&seen, Seen::Refused(Refusal::Guest(name)) if !name.is_empty()), "{seen:?}");
    }
    let take = Opening { take_over: true, ..Default::default() };
    assert_eq!(desk.open(&paired.record, take).await, connected);
    assert_eq!(guest.next().await, Seen::Refused(Refusal::TakenOver));

    // The visitor waits. A reconnect of its own is told to stop.
    let seen = guest.open(&visit.record, Opening::default()).await;
    assert_eq!(seen, Seen::Refused(Refusal::InUse));
    desk.client.disconnect();
    host.free().await;
    assert_eq!(guest.open(&visit.record, automatic()).await, Seen::Refused(Refusal::TakenOver));
    assert_eq!(guest.open(&visit.record, Opening::default()).await, connected);
}

/// A visitor who has the desktop of this Host.
async fn visiting(host: &Host) -> Desk {
    let guest = enter(host.way(), &host.code(Purpose::Temporary).await).await.unwrap();
    let visitor = Desk::new(guest.visit.unwrap());
    let seen = visitor.open(&guest.record, Opening::default()).await;
    assert_eq!(seen, Seen::Connected("Office".into()));
    visitor
}

/// Takes the desktop from this visitor.
async fn take_over(app: &App, paired: &PairedHostRecord, visitor: &Desk) -> Desk {
    let desk = app.desk();
    let take = Opening { take_over: true, ..Default::default() };
    assert_eq!(desk.open(paired, take).await, Seen::Connected("Office".into()));
    assert_eq!(visitor.next().await, Seen::Refused(Refusal::TakenOver));
    desk
}

/// Terminals and file transfers have their own connections.
#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(windows, ignore = "requires an ordinary user at the console, or the Host offers no terminal")]
async fn a_takeover_disturbs_no_terminal() {
    use crate::transport::terminal::{TerminalClientEvent as Term, TerminalConnection};

    let (host, app) = (Host::start("Office").await, App::new());
    let code = host.code(Purpose::LongTerm).await;
    let paired = app.enter(host.way(), &code).await.unwrap().record;
    let transport: Arc<dyn HostTransport> = Arc::new(app.codes.device.clone());
    let (terminal, output) =
        TerminalConnection::new(paired.clone(), "legacy".into(), "Client".into(), transport);
    terminal.connect((80, 24), None);
    timeout(Duration::from_secs(20), async {
        loop {
            match output.recv().await.unwrap().event {
                Term::Ready(_) => break,
                Term::Disconnected { reason, .. } => panic!("{reason}"),
                _ => {}
            }
        }
    })
    .await
    .expect("a terminal");
    let echo = async |word: &str| {
        // The shell puts the word together, so the typed line does not match.
        let (a, b) = word.split_at(3);
        let line = if cfg!(windows) {
            format!("cmd /c \"echo {a}^{b}\"\r")
        } else {
            format!("echo {a}''{b}\r")
        };
        terminal.send_input(line.as_bytes()).unwrap();
        let mut text = String::new();
        timeout(Duration::from_secs(20), async {
            while !text.contains(word) {
                match output.recv().await.unwrap().event {
                    Term::Output { bytes, .. } => text += &String::from_utf8_lossy(&bytes),
                    Term::Disconnected { reason, .. } => panic!("{reason}"),
                    _ => {}
                }
            }
        })
        .await
        .unwrap_or_else(|_| panic!("no {word} in {text}"));
    };
    echo("before").await;
    let visitor = visiting(&host).await;
    let _desk = take_over(&app, &paired, &visitor).await;
    // The same shell on the same connection.
    echo("after_it").await;
    terminal.close();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_takeover_disturbs_no_transfer() {
    use crate::transport::file_transfer::{
        FileTransferClientEvent as File, FileTransferCommand, FileTransferConnection,
    };
    use deskpane_protocol::{ConflictDecision, ConflictPolicy};

    let (host, app) = (Host::start("Office").await, App::new());
    let received = host.rt.file_transfer_root.clone().unwrap();
    let code = host.code(Purpose::LongTerm).await;
    let paired = app.enter(host.way(), &code).await.unwrap().record;
    let transport: Arc<dyn HostTransport> = Arc::new(app.codes.device.clone());
    let (files, events) = FileTransferConnection::new(
        paired.clone(),
        "legacy".into(),
        "Client".into(),
        transport,
        Default::default(),
    );
    files.connect(None);
    let next = async || {
        let event = timeout(Duration::from_secs(60), events.recv()).await.unwrap().unwrap().event;
        if let File::Disconnected { reason, .. } = &event {
            panic!("{reason}");
        }
        event
    };
    let folder = loop {
        match next().await {
            File::Ready(_) => {
                files.send(FileTransferCommand::ListDir { request_id: "list".into(), path: None });
            }
            File::DirListing(list) => break list.path,
            _ => {}
        }
    };
    let local = tempfile::tempdir().unwrap();
    let data = |seed: u32| (0..4 * 1024 * 1024u32).map(|i| (i / 7 + seed) as u8).collect::<Vec<_>>();
    let (first, second) = (data(0), data(5));
    std::fs::write(local.path().join("a.bin"), &first).unwrap();
    std::fs::write(local.path().join("b.bin"), &second).unwrap();
    std::fs::write(received.join("b.bin"), "older").unwrap();

    let visitor = visiting(&host).await;
    files.send(FileTransferCommand::Upload {
        transfer_id: "upload".into(),
        local_sources: vec![local.path().join("a.bin"), local.path().join("b.bin")],
        remote_dest_dir: folder,
        conflict_policy: ConflictPolicy::Ask,
        resume_token: None,
    });
    // The question about the second file holds the transfer in the middle.
    let entry_id = loop {
        match next().await {
            File::ConflictRequired { entry_id, .. } => break entry_id,
            File::TransferCompleted { error_message, .. } => panic!("{error_message:?}"),
            _ => {}
        }
    };
    let content = |name: &str| std::fs::read(received.join(name)).unwrap_or_default();
    timeout(Duration::from_secs(60), async {
        while content("a.bin") != first {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the first file");

    let _desk = take_over(&app, &paired, &visitor).await;
    while let Ok(event) = events.try_recv() {
        let over = matches!(event.event, File::TransferCompleted { .. } | File::Disconnected { .. });
        assert!(!over, "{event:?}");
    }
    assert_eq!(content("b.bin"), b"older");
    files.send(FileTransferCommand::ResolveConflict {
        transfer_id: "upload".into(),
        entry_id,
        decision: ConflictDecision::Overwrite,
        apply_to_all: false,
    });
    loop {
        if let File::TransferCompleted { success, error_message, transferred_files, .. } = next().await {
            assert!(success && transferred_files == 2, "{transferred_files} {error_message:?}");
            break;
        }
    }
    assert!(content("a.bin") == first && content("b.bin") == second);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_paired_host_on_another_relay_is_looked_up_only_when_wanted() {
    let (_relay, url) = relay().await;
    let v2 = deskpane_iroh::ALPN_V2;
    let host = Peer::start(v2, Some(url.clone()), "K7Q2MX", Purpose::LongTerm, Reply::Accept).await;
    host.endpoint.online().await;
    let named = url.to_string().replacen("http:", "https:", 1);
    let body = format!(r#"{{"record":"{}"}}"#, record(&host.key, 1, &named));
    let (base, asked) = serve(http(200, "", &body)).await;
    let app = App::new();
    let directory = Arc::new(Directory::new(&base));
    let learned = directory.learned();
    let device = app.codes.device.clone().with_directory(directory.clone());
    let gone = EndpointAddr::new(host.endpoint.id()).with_ip_addr(([127, 0, 0, 1], 1).into());
    let address = format!("{PREFIX}{}", EndpointTicket::new(gone));
    let mut target = TransportTarget::new(address, 0, Some(host.endpoint.id().to_string()));
    assert!(device.connect(&target).await.is_err());
    assert_eq!(asked.load(Ordering::SeqCst), 0);
    target.wanted = true;
    // A desktop and a terminal that open together share the question.
    let (desktop, terminal) = tokio::join!(device.connect(&target), device.connect(&target));
    assert!(desktop.is_ok() && terminal.is_ok());
    assert_eq!(asked.load(Ordering::SeqCst), 1);
    timeout(Duration::from_secs(10), async {
        while directory.route(host.endpoint.id()).is_none() {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the Host answers over its relay");
    assert_eq!(directory.route(host.endpoint.id()), Some(url));
    drop((desktop, terminal));

    // The Host was busy, for example. The next dial with the same record goes
    // there at once. Only the first try of a dial that never asks can do that.
    for wanted in [false, true] {
        target.wanted = wanted;
        assert!(device.connect(&target).await.is_ok(), "{wanted}");
    }
    assert_eq!(asked.load(Ordering::SeqCst), 1);
    // The Host has not accepted a session, so nothing is saved.
    assert!(learned.try_recv().is_err());
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Session {
    Refuse,
    End,
    Accept,
}

/// A Host behind this relay that answers every Hello as set here.
async fn sessions(relay: RelayUrl) -> (Endpoint, SecretKey, Arc<parking_lot::Mutex<Session>>) {
    use deskpane_protocol::framing::{read_message, write_message};
    use deskpane_protocol::{
        ErrorCode, ErrorMessage, MessageBody, TerminalWelcome, Welcome, WireMessage,
        file_transfer::FileTransferWelcome,
    };
    let key = SecretKey::generate();
    let builder = Endpoint::builder(presets::Minimal)
        .secret_key(key.clone())
        .alpns(vec![deskpane_iroh::ALPN_V2.to_vec()]);
    let endpoint = deskpane_iroh::confine(builder, RelayMode::custom([relay]), 0).unwrap().bind().await.unwrap();
    let answer = Arc::new(parking_lot::Mutex::new(Session::Refuse));
    let (host, set) = (endpoint.clone(), answer.clone());
    tokio::spawn(async move {
        while let Some(incoming) = host.accept().await {
            let set = set.clone();
            tokio::spawn(async move {
                let Ok(connection) = incoming.await else { return };
                let Ok((mut send, mut recv)) = connection.accept_bi().await else { return };
                let Ok(Some(_)) = read_message(&mut recv).await else { return };
                let answer = *set.lock();
                let body = match answer {
                    Session::Refuse => MessageBody::Error(ErrorMessage {
                        code: ErrorCode::SessionBusy,
                        message: "busy".into(),
                        fatal: true,
                    }),
                    Session::End => {
                        let _ = send.finish();
                        connection.closed().await;
                        return;
                    }
                    Session::Accept => MessageBody::Welcome(Welcome {
                        session_id: "session".into(),
                        host_id: "host".into(),
                        host_name: "Office".into(),
                        capabilities: Default::default(),
                        control_enabled: true,
                        clipboard_enabled: false,
                        selected_display: None,
                        displays: vec![],
                        route_ticket: None,
                        heartbeat_interval_ms: 1000,
                        heartbeat_timeout_ms: 60_000,
                        file_transfer: Some(FileTransferWelcome {
                            session_id: "files".into(),
                            default_dir: "/".into(),
                            max_chunk_bytes: 1024,
                            max_concurrent_transfers: 1,
                            supports_resume: false,
                            platform_separator: "/".into(),
                        }),
                        terminal: Some(TerminalWelcome {
                            session_id: "terminal".into(),
                            resumed: false,
                            cols: 80,
                            rows: 24,
                            retention_ms: 0,
                            buffer_start_seq: 0,
                            next_output_seq: 0,
                        }),
                        app_catalog: None,
                        remote_app: None,
                        physical_interfaces: None,
                    }),
                };
                let _ = write_message(&mut send, &WireMessage::v1(body)).await;
                connection.closed().await;
            });
        }
    });
    (endpoint, key, answer)
}

/// The pairing of a Host whose saved address no longer works.
fn moved(id: deskpane_iroh::EndpointId) -> PairedHostRecord {
    let gone = EndpointAddr::new(id).with_ip_addr(([127, 0, 0, 1], 1).into());
    PairedHostRecord {
        host_id: deskpane_iroh::device_id(id),
        host_name: "Office".into(),
        address: format!("{PREFIX}{}", EndpointTicket::new(gone)),
        port: 0,
        cert_fingerprint: id.to_string(),
        auth_token: "token".into(),
        clipboard_enabled: false,
        selected_display_id: None,
        client_id: None,
        wake_interfaces: Vec::new(),
        power_capable: None,
    }
}

/// Opens a desktop, a terminal or the files, and tells whether it worked.
async fn session(kind: &str, record: &PairedHostRecord, transport: IrohTransport) -> bool {
    use crate::transport::{file_transfer::*, terminal::*};
    let (record, id, name) = (record.clone(), "client".to_owned(), "Client".to_owned());
    let opened = async {
        match kind {
            "desktop" => {
                let desk = Desk::new(transport);
                let seen = desk.open(&record, Opening::default()).await;
                seen == Seen::Connected("Office".into())
            }
            "terminal" => {
                let (terminal, events) = TerminalConnection::new(record, id, name, Arc::new(transport));
                terminal.connect((80, 24), None);
                loop {
                    match events.recv().await.unwrap().event {
                        TerminalClientEvent::Ready(_) => return true,
                        TerminalClientEvent::Disconnected { .. } => return false,
                        _ => {}
                    }
                }
            }
            _ => {
                let (files, events) =
                    FileTransferConnection::new(record, id, name, Arc::new(transport), Default::default());
                files.connect(None);
                loop {
                    match events.recv().await.unwrap().event {
                        FileTransferClientEvent::Ready(_) => return true,
                        FileTransferClientEvent::Disconnected { .. } => return false,
                        _ => {}
                    }
                }
            }
        }
    };
    timeout(Duration::from_secs(40), opened).await.expect("an answer")
}

#[tokio::test(flavor = "multi_thread")]
async fn a_relay_is_saved_once_and_only_after_an_accepted_session() {
    let (_relay, url) = relay().await;
    let check = async |kind: &str| {
        let (host, key, answer) = sessions(url.clone()).await;
        host.online().await;
        let id = host.id();
        let named = url.to_string().replacen("http:", "https:", 1);
        let body = format!(r#"{{"record":"{}"}}"#, record(&key, 1, &named));
        let (base, asked) = serve(http(200, "", &body)).await;
        let directory = Arc::new(Directory::new(&base));
        let learned = directory.learned();
        let app = App::new();
        let record = moved(id);
        for (reply, saved) in
            [(Session::Refuse, 0), (Session::End, 0), (Session::Accept, 1), (Session::Accept, 0)]
        {
            *answer.lock() = reply;
            let device = app.codes.device.clone().with_directory(directory.clone());
            assert_eq!(session(kind, &record, device).await, reply == Session::Accept, "{kind} {reply:?}");
            if saved == 1 {
                let route = timeout(Duration::from_secs(10), learned.recv()).await;
                assert_eq!(route.expect(kind).unwrap(), (id, url.clone()));
            }
            // The Host did answer there, so later dials know the way.
            assert_eq!(directory.route(id), Some(url.clone()), "{kind} {reply:?}");
            sleep(Duration::from_millis(100)).await;
            assert!(learned.is_empty(), "{kind} {reply:?}");
        }
        assert_eq!(asked.load(Ordering::SeqCst), 1);
    };
    tokio::join!(check("desktop"), check("terminal"), check("files"));
}

#[tokio::test(flavor = "multi_thread")]
async fn only_a_relay_over_which_the_host_answers_is_a_route() {
    let ((_one, here), (_two, elsewhere)) = (relay().await, relay().await);
    let v2 = deskpane_iroh::ALPN_V2;
    let host = Peer::start(v2, Some(here.clone()), "K7Q2MX", Purpose::LongTerm, Reply::Accept).await;
    host.endpoint.online().await;
    let named = elsewhere.to_string().replacen("http:", "https:", 1);
    let body = format!(r#"{{"record":"{}"}}"#, record(&host.key, 1, &named));
    let (base, asked) = serve(http(200, "", &body)).await;
    let directory = Arc::new(Directory::new(&base));
    let device = App::new().codes.device.clone().with_directory(directory.clone());
    let gone = EndpointAddr::new(host.endpoint.id()).with_ip_addr(([127, 0, 0, 1], 1).into());
    let address = format!("{PREFIX}{}", EndpointTicket::new(gone));
    let mut target = TransportTarget::new(address, 0, Some(host.endpoint.id().to_string()));
    target.wanted = true;
    assert!(device.connect(&target).await.is_err());
    assert_eq!(asked.load(Ordering::SeqCst), 1);
    assert!(directory.route(host.endpoint.id()).is_none());
}
