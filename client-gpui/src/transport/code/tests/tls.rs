//! The exchange over TLS, on networks without UDP and with Hosts without QUIC.
use super::*;
use crate::transport::{DeskPaneTransport, iroh::Bind};
use deskpane_host::config::TlsIdentity;
use tokio::{
    net::{TcpListener, TcpStream, UdpSocket},
    sync::mpsc,
    task::JoinHandle,
};
use tokio_rustls::server::TlsStream;

type Paired = Vec<(String, String)>;

/// A bound port where nobody ever answers.
async fn silent() -> (UdpSocket, u16) {
    let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let port = socket.local_addr().unwrap().port();
    (socket, port)
}

impl App {
    fn desk(&self) -> Desk {
        Desk::new(DeskPaneTransport(self.codes.device.clone()))
    }

    fn tls_id(&self) -> String {
        let key = load_secret(&self.dir.path().join("client_iroh.key")).unwrap();
        deskpane_code::tls_device_id(&key.public())
    }

    /// Enters the code and loses the app before the Host has saved.
    async fn enter_and_quit(&mut self, host: &Host, code: &str) -> std::sync::mpsc::Sender<()> {
        let hold = host.rt.hold_disk();
        let (codes, way, code) = (self.codes.clone(), host.way(), code.to_owned());
        let task = tokio::spawn(async move {
            let (code, name) = (Zeroizing::new(code), "Client".into());
            codes.run(Request { plan: Plan::New(way), code, name }).await
        });
        timeout(Duration::from_secs(20), async {
            while self.codes.pending.list().is_empty() {
                sleep(Duration::from_millis(5)).await;
            }
            // The Host gives the attempt back as soon as it believes the finish.
            while host.rt.code_attempts() != Some((0, 0)) {
                sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the Host began to save");
        task.abort();
        self.restart(None);
        hold
    }
}

/// Pairs over TLS and connects again, also after a restart of the app.
async fn pairs_and_connects(host: &Host, app: &mut App) -> PairedHostRecord {
    let code = host.code(Purpose::LongTerm).await;
    let Granted { attempt, record, visit } = app.enter(host.way(), &code).await.unwrap();
    assert!(visit.is_none());
    let (Way::Address { host: address, port }, certificate) = (host.way(), &record.cert_fingerprint)
    else {
        panic!()
    };
    assert_eq!((&record.address, record.port), (&address, port));
    assert_eq!(record.host_id, format!("tls:{certificate}"));
    assert_eq!(*certificate, host.certificate());
    assert_eq!(record.client_id, Some(app.tls_id()));
    assert_eq!(host.paired().await, [(app.tls_id(), record.auth_token.clone())]);
    // Only saving the pairing completes the attempt.
    let [entry] = &app.codes.pending.list()[..] else { panic!() };
    assert!(entry.attempt == attempt && matches!(entry.place, Place::Tls { .. }));
    app.codes.pending.remove(&attempt).unwrap();

    let text = serde_json::to_string(&record).unwrap();
    let saved: PairedHostRecord = serde_json::from_str(&text).unwrap();
    app.restart(None);
    connects(host, app, &saved).await;
    saved
}

async fn connects(host: &Host, app: &App, record: &PairedHostRecord) {
    let desk = app.desk();
    let seen = desk.open(record, Opening::default()).await;
    assert_eq!(seen, Seen::Connected("Office".into()));
    desk.client.disconnect();
    host.free().await;
}

impl Host {
    fn certificate(&self) -> String {
        let store = HostStore::new(self._dir.path()).unwrap();
        store.load_or_generate_tls("Office").unwrap().fingerprint_sha256
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_network_without_udp_still_allows_a_long_term_pairing() {
    let (host, mut app) = (Host::start("Office").await, App::new());
    let (_socket, port) = silent().await;
    app.codes.silent_udp = Some(port);
    app.codes.direct = Duration::from_millis(300);
    let record = pairs_and_connects(&host, &mut app).await;
    // The same network again, now with a saved pairing.
    connects(&host, &app, &record).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_short_code_preview_uses_the_saved_tls_identity_and_no_desktop_slot() {
    use crate::transport::snapshot::{request, SnapshotError};
    let host = Host::prepare("Office", |runtime| {
        let desktop = Arc::new(MockDesktopBackend::default());
        *desktop.preview.lock().unwrap() = Some(Box::new(|| {
            Ok(deskpane_host::preview::frost_bgra(128, 80, 512, &[72; 128 * 80 * 4]).unwrap())
        }));
        runtime.desktop = desktop;
    }).await;
    let app = App::new();
    let code = host.code(Purpose::LongTerm).await;
    let record = app.enter(host.way(), &code).await.unwrap().record;
    assert_eq!(record.client_id, Some(app.tls_id()));
    let ask = |check| request(Arc::new(DeskPaneTransport(app.codes.device.clone())),
        record.clone(), "legacy".into(), "Client".into(), check);
    assert!(ask(false).await.unwrap().is_some());
    assert_eq!(ask(true).await.unwrap(), None, "no capture or cooldown for checks");
    assert!(host.rt.active_session_client_id.lock().await.is_none());
    assert!(host.rt.revoke_client(&app.tls_id()).await.unwrap());
    assert_eq!(ask(true).await, Err(SnapshotError::Revoked));
}

/// The connection over TCP is already there. It must not matter why there is
/// none over UDP.
#[tokio::test(flavor = "multi_thread")]
async fn a_computer_that_gets_no_udp_socket_pairs_over_tcp() {
    let host = Host::start("Office").await;
    for bind in [Bind::Fails, Bind::Takes(Duration::from_secs(3600))] {
        let mut app = App::new();
        app.codes.bind = bind;
        if let Bind::Takes(_) = bind {
            app.codes.direct = Duration::from_millis(300);
        }
        let code = host.code(Purpose::LongTerm).await;
        let granted = app.enter(host.way(), &code).await.unwrap();
        assert!(granted.record.host_id.starts_with("tls:"), "{bind:?}");
        connects(&host, &app, &granted.record).await;
    }
    // Every other way has only UDP, and says what is wrong.
    let mut app = App::new();
    app.codes.bind = Bind::Fails;
    let nearby = Way::Nearby(host.behind(host.quic()));
    let result = app.enter(nearby, "K7Q-2MX").await;
    assert!(matches!(&result, Err(Failure::Other(text)) if text == tr::network_error()), "{result:?}");
}

/// The three seconds are for everything before the first message.
#[tokio::test(start_paused = true)]
async fn binding_and_dialing_share_three_seconds() {
    let (_socket, port) = silent().await;
    let way = Way::Address { host: "127.0.0.1".into(), port };
    for bind in [Bind::Works, Bind::Takes(Duration::from_secs(2)), Bind::Takes(Duration::MAX)] {
        let mut app = App::new();
        (app.codes.bind, app.codes.direct) = (bind, DIRECT);
        let addr = EndpointAddr::new(SecretKey::generate().public())
            .with_ip_addr(([127, 0, 0, 1], port).into());
        let start = tokio::time::Instant::now();
        let udp = Some((port, app.codes.direct_end()));
        let result = app.codes.open(&way, Found { addr, entry: None, udp }).await;
        assert!(matches!(result, Err(Failure::UdpSilent(silent)) if silent == port), "{bind:?}");
        let took = start.elapsed();
        assert!((3000..3050).contains(&took.as_millis()), "{bind:?}: {took:?}");
    }
}

static SCANS: AtomicUsize = AtomicUsize::new(0);

/// Lists the network interfaces like a slow Windows computer.
fn slow_scan(_: SocketAddr, _: SocketAddr) -> bool {
    SCANS.fetch_add(1, Ordering::SeqCst);
    std::thread::sleep(Duration::from_secs(4));
    true
}

/// On one runtime thread, which the slow computer must not take. A pass makes
/// the look at the network needless. Without one it ends with the time that
/// all of this has.
#[tokio::test]
async fn a_slow_look_at_the_network_never_delays_the_fallback() {
    let (_socket, udp) = silent().await;
    let key = SecretKey::generate().public();
    for pass in [true, false] {
        let (used, mut uses) = mpsc::unbounded_channel();
        let quic = Some((key, udp));
        let (way, ..) = false_host_with(quic, pass, move |mut client| {
            let used = used.clone();
            async move {
                if read(&mut client).await.is_some() {
                    let _ = used.send(());
                }
            }
        })
        .await;
        let mut app = App::new();
        (app.codes.scan, app.codes.direct) = (slow_scan, Duration::from_millis(1000));
        let start = std::time::Instant::now();
        let failure = app.enter(way, "K7Q-2MX").await.unwrap_err();
        let took = start.elapsed();
        assert!(took >= Duration::from_secs(1) && took < Duration::from_secs(3), "{pass} {took:?}");
        assert!(matches!(failure, Failure::UdpSilent(port) if port == udp), "{pass} {failure:?}");
        // Only with the pass is it certain that the Host takes it over TCP.
        assert_eq!(uses.try_recv().is_ok(), pass);
        assert_eq!(SCANS.load(Ordering::SeqCst), usize::from(!pass));
    }
}

/// The Host has answered over QUIC, but gave no pass. The check of that path
/// shares the three seconds, and TCP is still there after it.
#[tokio::test(flavor = "multi_thread")]
async fn a_slow_check_of_the_path_leaves_the_code_to_tcp() {
    const NEVER: Duration = Duration::from_secs(3600);
    let case = async |slow, near: bool, expected, tcp| {
        let reply = Reply::RefuseEarly(Reason::Refused);
        let peer = Peer::start(ALPN, None, "K7Q-2MX", Purpose::LongTerm, reply).await;
        let quic = Some((peer.endpoint.id(), peer.endpoint.bound_sockets()[0].port()));
        let (used, mut uses) = mpsc::unbounded_channel();
        let (way, ..) = false_host_with(quic, false, move |mut client| {
            let used = used.clone();
            async move {
                if read(&mut client).await.is_some() {
                    let _ = used.send(());
                }
            }
        })
        .await;
        let mut app = App::new();
        app.codes.scan = if near { |_, _| true } else { |_, _| false };
        app.codes.slow_path = Some(slow);
        let failure = app.enter(way, "K7Q-2MX").await.unwrap_err();
        // Over QUIC the Host would have said something else.
        assert_eq!(format!("{failure:?}"), expected);
        assert_eq!(uses.try_recv().is_ok(), tcp);
    };
    let all = async {
        tokio::join!(
            case(Duration::ZERO, true, "NotAdmitted", false),
            case(NEVER, true, "Busy", true),
            case(NEVER, false, "Busy", false),
        )
    };
    // The limit is the one of `Codes::direct`, for busy computers.
    timeout(Duration::from_secs(60), all).await.expect("the check has an end");
}

/// The Host proves the code after 28 of the 30 seconds and then says nothing.
#[tokio::test(start_paused = true)]
async fn a_late_proof_leaves_it_unclear_what_became_of_the_code() {
    for (purpose, expected) in
        [(Purpose::Temporary, "DirectUnclear"), (Purpose::LongTerm, "Unfinished")]
    {
        let (near, mut far) = tokio::io::duplex(1 << 16);
        let bound = || Bound::tls([3; 32], Bytes([4; 32]));
        let host = tokio::spawn(async move {
            let asked = Asked::parse(bound(), read(&mut far).await.unwrap()).unwrap();
            sleep(Duration::from_secs(28)).await;
            let code = Code::parse("K7Q-2MX").unwrap();
            let (_, reply) = asked.answer(Some((&code, purpose))).unwrap();
            write(&mut far, &reply).await.unwrap();
            assert!(matches!(read(&mut far).await, Some(Message::CodeFinish { .. })));
            sleep(Duration::from_secs(60)).await;
        });
        let app = App::new();
        let certificate = "03".repeat(32);
        let place = Place::Tls { host: "127.0.0.1".into(), port: 1, certificate };
        let line = Line {
            stream: Box::new(near),
            bound: bound(),
            tls: true,
            place: &place,
            code: "K7Q-2MX",
            name: "Client",
        };
        let start = tokio::time::Instant::now();
        let mut proven = None;
        let stop = app.codes.exchange(line, Start { entry: None, retry: None }, &mut proven).await;
        let took = start.elapsed().as_secs_f32();
        assert!((29.9..30.1).contains(&took), "{purpose:?} {took}");
        let said = match stop {
            Err(Stop::Early(failure)) => format!("{failure:?}"),
            Err(Stop::Lost) => "Unfinished".into(),
            _ => panic!("{purpose:?}"),
        };
        assert_eq!(said, expected);
        host.abort();
    }
}

/// Once the Host has answered over QUIC, the other connection stays unused.
#[tokio::test(flavor = "multi_thread")]
async fn an_exchange_that_has_begun_never_moves_to_tcp() {
    for (alpn, reply, expected) in [
        (ALPN, Reply::RefuseEarly(Reason::Refused), "NotAdmitted"),
        (ALPN, Reply::RefuseEarly(Reason::Busy), "Busy"),
        (ALPN, Reply::Hangup, "NoAnswer"),
        (ALPN, Reply::Refuse(Reason::CodeUsed), "CodeUsed"),
        (&b"deskpane/other"[..], Reply::Accept, "OldHost"),
    ] {
        let peer = Peer::start(alpn, None, "K7Q-2MX", Purpose::LongTerm, reply).await;
        let quic = Some((peer.endpoint.id(), peer.endpoint.bound_sockets()[0].port()));
        let (used, mut uses) = mpsc::unbounded_channel();
        let (way, ..) = false_host(quic, move |mut client| {
            let used = used.clone();
            async move {
                if read(&mut client).await.is_some() {
                    used.send(()).unwrap();
                }
            }
        })
        .await;
        let failure = App::new().enter(way, "K7Q-2MX").await.unwrap_err();
        assert_eq!(format!("{failure:?}"), expected);
        assert!(uses.try_recv().is_err(), "{expected}: sent over TCP too");
    }
}

/// The code is right, but there would be no picture. Only the Host knows
/// whether the code can be used again.
#[tokio::test(flavor = "multi_thread")]
async fn only_a_refusal_promises_that_the_code_stays_valid() {
    for (answer, expected) in [
        (Some(Reason::DirectRequired), "DirectRequired"),
        (Some(Reason::CodeUsed), "CodeUsed"),
        (Some(Reason::Busy), "DirectUnclear"),
        (None, "DirectUnclear"),
    ] {
        let certificate = Arc::new(std::sync::OnceLock::<String>::new());
        let own = certificate.clone();
        let (way, identity, _task) = impostor(move |mut client| {
            let own = own.clone();
            async move {
                let own = own.get().unwrap();
                let own = std::array::from_fn(|i| u8::from_str_radix(&own[2 * i..2 * i + 2], 16).unwrap());
                let tls = client.get_ref().1;
                let exporter = tls.export_keying_material([0; 32], EXPORTER_LABEL, Some(b""));
                let bound = Bound::tls(own, Bytes(exporter.unwrap()));
                let asked = Asked::parse(bound, read(&mut client).await.unwrap()).unwrap();
                let code = Code::parse("K7Q-2MX").unwrap();
                let (_, reply) = asked.answer(Some((&code, Purpose::Temporary))).unwrap();
                write(&mut client, &reply).await.unwrap();
                assert!(matches!(read(&mut client).await, Some(Message::CodeFinish { .. })));
                if let Some(reason) = answer {
                    write(&mut client, &Message::CodeError { reason }).await.unwrap();
                }
            }
        })
        .await;
        certificate.set(identity.fingerprint_sha256).unwrap();
        let failure = App::new().enter(way, "K7Q-2MX").await.unwrap_err();
        assert_eq!(format!("{failure:?}"), expected);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_host_without_quic_can_be_paired() {
    let (host, mut app) = (Host::without_quic("Office").await, App::new());
    let record = pairs_and_connects(&host, &mut app).await;
    // The token belongs to the proven device. Without its name in the Hello,
    // the general one of the app is somebody else.
    let unnamed = PairedHostRecord { client_id: None, ..record.clone() };
    let seen = app.desk().open(&unnamed, Opening::default()).await;
    assert!(matches!(seen, Seen::Error(_)), "{seen:?}");
    connects(&host, &app, &record).await;
}

/// Two devices enter the same code at the same time, over the same way or not.
#[tokio::test(flavor = "multi_thread")]
async fn only_one_of_two_devices_gets_a_code() {
    let host = Host::start("Office").await;
    for (a, b) in [(Bind::Fails, Bind::Fails), (Bind::Fails, Bind::Works)] {
        let before = host.paired().await;
        let code = host.code(Purpose::LongTerm).await;
        let enter = async |bind| {
            let mut app = App::new();
            app.codes.bind = bind;
            app.enter(host.way(), &code).await
        };
        let results = tokio::join!(enter(a), enter(b));
        let (granted, refused) = match results {
            (Ok(granted), Err(refused)) | (Err(refused), Ok(granted)) => (granted, refused),
            both => panic!("{both:?}"),
        };
        assert!(matches!(refused, Failure::CodeUsed), "{refused:?}");
        let mut after = host.paired().await;
        after.retain(|device| !before.contains(device));
        assert_eq!(after.len(), 1);
        assert_eq!(after[0].1, granted.record.auth_token);
    }
}

/// The pairing stays with TLS, whatever happens to QUIC later.
#[tokio::test(flavor = "multi_thread")]
async fn a_pairing_over_tls_connects_with_and_without_quic() {
    let (mut host, mut app) = (Host::without_quic("Office").await, App::new());
    let record = pairs_and_connects(&host, &mut app).await;
    let quic = IrohServer::start_with_options(host.rt.clone(), 0, true).await;
    host.quic = Some(quic.unwrap().unwrap());
    connects(&host, &app, &record).await;
    host.quic.take().unwrap().shutdown().await;
    connects(&host, &app, &record).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_temporary_code_over_tls_stays_valid_for_another_network() {
    let (host, mut app) = (Host::start("Office").await, App::new());
    let code = host.code(Purpose::Temporary).await;
    let (_socket, port) = silent().await;
    app.codes.silent_udp = Some(port);
    app.codes.direct = Duration::from_millis(300);
    for _ in 0..2 {
        let refused = app.enter(host.way(), &code).await;
        assert!(matches!(refused, Err(Failure::DirectRequired)), "{refused:?}");
    }
    assert_eq!(host.rt.code_attempts(), Some((0, 0)));
    assert_eq!(app.files(), Vec::<String>::new());
    assert!(host.paired().await.is_empty());

    app.restart(None);
    let granted = app.enter(host.way(), &code).await.unwrap();
    let desk = Desk::new(granted.visit.unwrap());
    let seen = desk.open(&granted.record, Opening::default()).await;
    assert_eq!(seen, Seen::Connected("Office".into()));
}

/// Another Host with its own pairing, and what must not change.
struct Bystander {
    host: Host,
    record: PairedHostRecord,
    key: Vec<u8>,
    paired: Paired,
}

impl Bystander {
    async fn pair(app: &App) -> Self {
        let host = Host::start("Office").await;
        let granted = app.enter(host.way(), &host.code(Purpose::LongTerm).await).await.unwrap();
        app.codes.pending.remove(&granted.attempt).unwrap();
        let paired = host.paired().await;
        Self { host, record: granted.record, key: app.key(), paired }
    }

    async fn check(&self, app: &App) {
        assert_eq!(app.key(), self.key);
        assert_eq!(self.host.paired().await, self.paired);
        connects(&self.host, app, &self.record).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_finish_that_never_arrived_ends_only_its_own_attempt() {
    let (host, mut app) = (Host::without_quic("Office").await, App::new());
    let other = Bystander::pair(&app).await;
    let code = host.code(Purpose::LongTerm).await;
    app.restart(Some(Cut::BeforeFinish));
    assert!(matches!(app.enter(host.way(), &code).await, Err(Failure::Unfinished(_))));
    app.restart(None);
    let [entry] = &app.codes.pending.list()[..] else { panic!() };
    let retried = app.retry(entry.clone(), &code).await;
    assert!(matches!(retried, Err(Failure::RetryUnknown)), "{retried:?}");
    assert!(app.codes.pending.list().is_empty() && host.paired().await.is_empty());
    assert_eq!(host.rt.code_attempts(), Some((1, 1)));
    other.check(&app).await;
    // The user enters the code again.
    app.enter(host.way(), &code).await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_restart_fetches_a_lost_result_over_tls() {
    let (host, mut app) = (Host::without_quic("Office").await, App::new());
    let other = Bystander::pair(&app).await;
    let code = host.code(Purpose::LongTerm).await;
    app.restart(Some(Cut::BeforeResult));
    assert!(matches!(app.enter(host.way(), &code).await, Err(Failure::Unfinished(_))));
    let paired = host.paired().await;
    // Another code is in use by now. None of its attempts may be taken.
    let unused = host.code(Purpose::LongTerm).await;
    app.restart(None);
    let [entry] = &app.codes.pending.list()[..] else { panic!() };
    let wrong = app.retry(entry.clone(), &unused).await;
    assert!(matches!(wrong, Err(Failure::WrongRetryCode)), "{wrong:?}");
    assert_eq!(app.codes.pending.list(), [entry.clone()]);
    let granted = app.retry(entry.clone(), &code).await.unwrap();
    assert_eq!([(app.tls_id(), granted.record.auth_token.clone())], paired[..]);
    assert_eq!(host.paired().await, paired);
    assert_eq!(host.rt.code_attempts(), Some((0, 0)));
    connects(&host, &app, &granted.record).await;
    other.check(&app).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_open_app_fetches_a_lost_result_over_tls_by_itself() {
    let (host, mut app) = (Host::without_quic("Office").await, App::new());
    let code = host.code(Purpose::LongTerm).await;
    app.restart(Some(Cut::LostResult));
    let granted = app.enter(host.way(), &code).await.unwrap();
    assert_eq!(host.paired().await, [(app.tls_id(), granted.record.auth_token)]);
}

#[tokio::test(flavor = "multi_thread")]
async fn another_device_cannot_fetch_the_result() {
    let (host, mut app, thief) = (Host::without_quic("Office").await, App::new(), App::new());
    let code = host.code(Purpose::LongTerm).await;
    app.restart(Some(Cut::BeforeResult));
    assert!(app.enter(host.way(), &code).await.is_err());
    app.restart(None);
    let [entry] = &app.codes.pending.list()[..] else { panic!() };
    let stolen = thief.retry(entry.clone(), &code).await;
    assert!(matches!(stolen, Err(Failure::RetryUnknown)), "{stolen:?}");
    let granted = app.retry(entry.clone(), &code).await.unwrap();
    assert_eq!(host.paired().await, [(app.tls_id(), granted.record.auth_token)]);
}

/// 127.0.0.1 is not the LAN for a Host, so every attempt needs a new pass.
#[tokio::test(flavor = "multi_thread")]
async fn a_restart_while_the_host_saves_resumes_the_same_attempt() {
    let (host, mut app) = (Host::without_quic("Office").await, App::new());
    let other = Bystander::pair(&app).await;
    let code = host.code(Purpose::LongTerm).await;
    let hold = app.enter_and_quit(&host, &code).await;
    assert!(host.paired().await.is_empty());
    // Someone has already used up an attempt of the next code.
    let next = host.code(Purpose::LongTerm).await;
    assert!(matches!(App::new().enter(host.way(), "AAA-AAA").await, Err(Failure::WrongCode)));
    let before = Some((1, 1));
    assert_eq!(host.rt.code_attempts(), before);
    let [entry] = &app.codes.pending.list()[..] else { panic!() };
    // The user gives up once. That keeps the entry.
    let impatient = timeout(Duration::from_millis(300), app.retry(entry.clone(), &code)).await;
    assert!(impatient.is_err());
    assert_eq!(app.codes.pending.list(), [entry.clone()]);
    let release = async {
        sleep(Duration::from_millis(400)).await;
        assert!(host.paired().await.is_empty());
        drop(hold);
    };
    let (granted, ()) = tokio::join!(app.retry(entry.clone(), &code), release);
    let granted = granted.unwrap();
    assert_eq!(granted.attempt, entry.attempt);
    assert_eq!(host.paired().await, [(app.tls_id(), granted.record.auth_token.clone())]);
    assert_eq!(host.rt.code_attempts(), before);
    connects(&host, &app, &granted.record).await;
    other.check(&app).await;
    App::new().enter(host.way(), &next).await.unwrap();
}

/// A server with its own certificate that answers `locate` without a key.
async fn impostor<F, Work>(serve: F) -> (Way, TlsIdentity, JoinHandle<()>)
where
    F: Fn(TlsStream<TcpStream>) -> Work + Send + 'static,
    Work: Future<Output = ()> + Send + 'static,
{
    false_host(None, serve).await
}

/// The same, but it names this key and port.
async fn false_host<F, Work>(
    quic: Option<(EndpointId, u16)>,
    serve: F,
) -> (Way, TlsIdentity, JoinHandle<()>)
where
    F: Fn(TlsStream<TcpStream>) -> Work + Send + 'static,
    Work: Future<Output = ()> + Send + 'static,
{
    false_host_with(quic, true, serve).await
}

/// The same with or without a pass.
async fn false_host_with<F, Work>(
    quic: Option<(EndpointId, u16)>,
    pass: bool,
    serve: F,
) -> (Way, TlsIdentity, JoinHandle<()>)
where
    F: Fn(TlsStream<TcpStream>) -> Work + Send + 'static,
    Work: Future<Output = ()> + Send + 'static,
{
    let dir = tempfile::tempdir().unwrap();
    let identity = HostStore::new(dir.path()).unwrap().load_or_generate_tls("False").unwrap();
    let acceptor = deskpane_host::server::build_tls_acceptor(&identity).unwrap();
    let socket = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = socket.local_addr().unwrap().port();
    let task = tokio::spawn(async move {
        while let Ok((tcp, _)) = socket.accept().await {
            let Ok(mut stream) = acceptor.accept(tcp).await else { continue };
            let Ok(length) = stream.read_u32().await else { continue };
            stream.read_exact(&mut vec![0; length as usize]).await.unwrap();
            let pass = match pass {
                true => serde_json::to_string(&Bytes([5; 32])).unwrap(),
                false => "null".into(),
            };
            let quic = quic
                .map(|(key, port)| format!(r#""key":"{key}","port":{port},"#))
                .unwrap_or_default();
            let answer =
                format!(r#"{{"version":1,"type":"location","payload":{{{quic}"pass":{pass}}}}}"#);
            stream.write_u32(answer.len() as u32).await.unwrap();
            stream.write_all(answer.as_bytes()).await.unwrap();
            stream.flush().await.unwrap();
            tokio::spawn(serve(stream));
        }
    });
    (Way::Address { host: "127.0.0.1".into(), port }, identity, task)
}

/// It passes everything on to the real Host, whose certificate it lacks.
#[tokio::test(flavor = "multi_thread")]
async fn a_false_host_with_its_own_certificate_gets_no_finish() {
    let (host, app) = (Host::without_quic("Office").await, App::new());
    let code = host.code(Purpose::LongTerm).await;
    let real = host.tls.local_addr;
    let (seen, mut frames) = mpsc::unbounded_channel();
    let (way, identity, task) = impostor(move |mut client| {
        let seen = seen.clone();
        async move {
            let located = locate(&real.ip().to_string(), real.port(), None).await.unwrap();
            let mut host = located.stream;
            while let Some(message) = read(&mut client).await {
                let first = matches!(message, Message::CodeStart { .. });
                seen.send(first).unwrap();
                // The false Host may use the pass that it got itself.
                let message = match message {
                    Message::CodeStart { version, attempt, retry, ke1, .. } => {
                        let entry = located.pass.as_ref().map(|p| Entry::Pass(Bytes(p.0)));
                        Message::CodeStart { version, entry, attempt, retry, ke1 }
                    }
                    other => other,
                };
                write(&mut host, &message).await.unwrap();
                let Some(reply) = read(&mut host).await else { return };
                assert!(matches!(reply, Message::CodeReply { .. }));
                write(&mut client, &reply).await.unwrap();
            }
        }
    })
    .await;
    assert_ne!(identity.fingerprint_sha256, host.certificate());
    let result = app.enter(way, &code).await;
    assert!(matches!(result, Err(Failure::WrongCode)), "{result:?}");
    task.abort();
    assert_eq!(frames.recv().await, Some(true));
    sleep(Duration::from_millis(200)).await;
    assert!(frames.try_recv().is_err(), "nothing followed the first message");
    assert_eq!(app.files(), Vec::<String>::new());
    assert!(host.paired().await.is_empty());
    assert_eq!(host.rt.code_attempts(), Some((1, 1)));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refusal_before_the_proof_never_calls_the_code_wrong() {
    let app = App::new();
    for reason in [Reason::Refused, Reason::Busy, Reason::DirectRequired] {
        let (way, ..) = impostor(move |mut client| async move {
            read(&mut client).await.unwrap();
            write(&mut client, &Message::CodeError { reason }).await.unwrap();
        })
        .await;
        let result = app.enter(way, "K7Q-2MX").await;
        match reason {
            Reason::Busy => assert!(matches!(result, Err(Failure::Busy)), "{result:?}"),
            _ => assert!(matches!(result, Err(Failure::NotAdmitted)), "{result:?}"),
        }
    }
    // An older Host answers the question and closes.
    let (way, ..) = impostor(|_| async {}).await;
    let result = app.enter(way, "K7Q-2MX").await;
    assert!(matches!(result, Err(Failure::NoEndpoint)), "{result:?}");
    assert_eq!(app.files(), Vec::<String>::new());
}

/// Somebody else has the address when the app asks again.
#[tokio::test(flavor = "multi_thread")]
async fn a_result_is_asked_only_from_the_same_certificate() {
    let (host, mut app) = (Host::without_quic("Office").await, App::new());
    let code = host.code(Purpose::LongTerm).await;
    app.restart(Some(Cut::BeforeResult));
    assert!(app.enter(host.way(), &code).await.is_err());
    app.restart(None);
    let [entry] = &app.codes.pending.list()[..] else { panic!() };
    let (way, ..) = impostor(|_| async { panic!("the client went on") }).await;
    let (Way::Address { host: address, port }, Place::Tls { certificate, .. }) =
        (way, entry.place.clone())
    else {
        panic!()
    };
    let moved = Pending { place: Place::Tls { host: address, port, certificate }, ..entry.clone() };
    let result = app.retry(moved, &code).await;
    assert!(matches!(&result, Err(Failure::Other(text)) if text == tr::host_identity_changed()), "{result:?}");
    assert_eq!(app.codes.pending.list(), [entry.clone()]);
    app.retry(entry.clone(), &code).await.unwrap();
}
