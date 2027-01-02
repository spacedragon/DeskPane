//! Finding, pairing with, watching, reconnecting to and being revoked by a
//! temporary Host with a synthetic desktop, through the application's own
//! transport and the Host that runs inside the application.
//!
//! By default everything stays on 127.0.0.1 and a connection ticket replaces
//! discovery. DESKPANE_TEST_DISCOVERY=1 attempts multicast discovery and nearby
//! approval. Both peers run here, so the LAN check can reject the local address
//! with lan_only. Only the temporary Host's random identity is ever contacted.

use std::{
    net::{SocketAddr, TcpListener, UdpSocket},
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};

use deskpane_gpui::{
    model::store::{PairedHostRecord, PairingStore},
    transport::{
        DeskPaneTransport, HostClientEvent, HostSessionClient, IrohTransport, PairOutcome,
        RouteRefresh, discover,
    },
};
use deskpane_host::{
    config::HostStore,
    desktop::mock::{MockDesktopBackend, RecordedInput},
    local::{ForegroundHost, ForegroundOptions, Request, Snapshot},
};
use deskpane_iroh::{EndpointAddr, EndpointId, LanHost, parse_ticket};
use deskpane_protocol::{
    ControlState, InputEvent, InputEventMessage, KeyCode, MessageBody, WireMessage,
};

const NAME: &str = "DeskPane-Probe";
type Events = async_channel::Receiver<HostClientEvent>;
type Found = async_channel::Receiver<Result<(EndpointId, Option<LanHost>), String>>;

fn until<T>(what: &str, seconds: u64, mut check: impl FnMut() -> Option<T>) -> T {
    let start = Instant::now();
    loop {
        if let Some(value) = check() {
            return value;
        }
        assert!(
            start.elapsed() < Duration::from_secs(seconds),
            "timed out: {what}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// A port that nobody uses, for TCP and UDP alike.
fn free_port() -> u16 {
    until("free port", 5, || {
        let tcp = TcpListener::bind("127.0.0.1:0").ok()?;
        let address = tcp.local_addr().ok()?;
        UdpSocket::bind(address).ok().map(|_| address.port())
    })
}

struct Host {
    host: ForegroundHost,
    desktop: Arc<MockDesktopBackend>,
}

impl Host {
    fn start(dir: &Path, port: u16) -> Self {
        let desktop = Arc::new(MockDesktopBackend::default());
        let ip = if deskpane_iroh::loopback_only() {
            [127, 0, 0, 1]
        } else {
            [0, 0, 0, 0]
        };
        let host = ForegroundHost::start(ForegroundOptions {
            dir: dir.join("host"),
            listen: (ip, port).into(),
            desktop: desktop.clone(),
            input_error: Box::new(|| None),
            ordinary: || true,
            configure: Box::new(|host| {
                host.video_stream_provider = None;
                host.audio_stream_provider = None;
            }),
        })
        .unwrap();
        assert_eq!(host.address.port(), port);
        Self { host, desktop }
    }

    fn call(&self, request: Request) -> Snapshot {
        self.host.call(request).unwrap()
    }

    fn status(&self) -> Snapshot {
        self.call(Request::Status {})
    }

    fn id(&self) -> String {
        self.status().iroh.expect("QUIC is running").endpoint_id
    }

    fn keys(&self) -> Vec<bool> {
        let inputs = self.desktop.recorded_inputs();
        inputs
            .iter()
            .filter_map(|input| match input {
                RecordedInput::Key { pressed, .. } => Some(*pressed),
                _ => None,
            })
            .collect()
    }
}

fn address(ticket: &str) -> EndpointAddr {
    parse_ticket(ticket.trim_start_matches("iroh:")).unwrap()
}

fn has_port(address: &EndpointAddr, port: u16) -> bool {
    address.ip_addrs().any(|a: &SocketAddr| a.port() == port)
}

/// Waits for our Host at this port. Any other Host is counted and left alone.
fn find(found: &Found, id: &str, port: u16) -> String {
    let (start, mut others) = (Instant::now(), 0);
    let host = until("discovery", 30, || match found.try_recv().ok()? {
        Err(error) => panic!("discovery: {error}"),
        Ok((key, _)) if key.to_string() != id => {
            others += 1;
            None
        }
        Ok((_, host)) => host.filter(|h| has_port(&address(&h.ticket), port)),
    });
    println!("found after {:?}, {others} other updates", start.elapsed());
    assert_eq!(host.name, NAME);
    assert_eq!(address(&host.ticket).relay_urls().count(), 0);
    format!("iroh:{}", host.ticket)
}

struct Visitor {
    client: HostSessionClient,
    events: Events,
    sequence: u64,
}

impl Visitor {
    fn pair(&self, route: &str, id: &str, attempt: u64) {
        self.client.pair_nearby(route.into(), id.into(), "Visitor".into(), attempt);
    }

    fn paired(&self, attempt: u64) -> PairOutcome {
        until("pairing result", 20, || {
            match self.events.try_recv().ok()? {
                HostClientEvent::PairFinished(n, result) if n == attempt => Some(result.unwrap()),
                _ => None,
            }
        })
    }

    fn connect(&self, record: &PairedHostRecord) -> Option<Box<RouteRefresh>> {
        let start = Instant::now();
        self.client
            .connect(record.clone(), "legacy".into(), "Visitor".into());
        let routes = until("connected", 15, || match self.events.try_recv().ok()? {
            HostClientEvent::Connected { routes, .. } => Some(routes),
            HostClientEvent::Disconnected { reason, .. } => panic!("refused: {reason}"),
            _ => None,
        });
        println!("connected after {:?}", start.elapsed());
        routes
    }

    fn gone(&self) {
        until("end of the session", 15, || {
            matches!(
                self.events.try_recv().ok()?,
                HostClientEvent::Disconnected { .. }
            )
            .then_some(())
        });
    }

    fn key(&mut self, pressed: bool) {
        self.sequence += 1;
        let key = InputEvent::Key {
            key: KeyCode::KeyA,
            pressed,
            repeat: false,
        };
        self.client.send(WireMessage::v1(MessageBody::InputEvent(
            InputEventMessage::display(self.sequence, key),
        )));
    }

    fn control(&self, active: bool) {
        self.client
            .send(WireMessage::v1(MessageBody::ControlState(ControlState {
                text_control_epoch: None,
                active,
                reason: "test".into(),
            })));
    }
}

#[path = "support/exchange.rs"]
mod exchange;

#[test]
fn a_temporary_host_is_found_paired_watched_reconnected_and_revoked() {
    let discovery = std::env::var_os("DESKPANE_TEST_DISCOVERY").is_some_and(|v| v == "1");
    if !discovery {
        // Set before any other thread exists. This file has only this test.
        unsafe { std::env::set_var(deskpane_iroh::LOOPBACK_VAR, "1") };
    }
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let store = HostStore::new(dir.join("host")).unwrap();
    let mut state = store.load_state().unwrap();
    state.host_name = NAME.into();
    store.save_state(&state).unwrap();
    std::fs::write(dir.join("host/iroh.json"), r#"{"relay_url":"off"}"#).unwrap();

    // 1. Find the Host, or take its ticket.
    let found = discovery.then(discover);
    let port = free_port();
    let host = Host::start(dir, port);
    let id = host.id();
    let route = match &found {
        Some(found) => find(found, &id, port),
        None => format!(
            "iroh:{}",
            until("ticket", 10, || host.status().addresses.ticket)
        ),
    };
    assert!(has_port(&address(&route), port));

    // 2. Pair. Only nearby requests require a decision after submission.
    let transport = Arc::new(DeskPaneTransport(IrohTransport::new(
        dir.join("client.key"),
    )));
    let (client, events) = HostSessionClient::new(transport.clone());
    let mut visitor = Visitor {
        client,
        events,
        sequence: 0,
    };
    if !discovery {
        let code = host.call(deskpane_host::local::Use::Pair.request(false)).code.unwrap();
        let record = tokio::runtime::Runtime::new().unwrap().block_on(exchange::pair(
            transport.0.clone(), "Visitor",
            deskpane_gpui::transport::code::Way::Address { host: "127.0.0.1".into(), port }, code));
        assert_eq!(record.cert_fingerprint, id);
        return watch_reconnect_and_revoke(dir, host, &mut visitor, record, None, port);
    }
    for (attempt, approve) in [(1, false), (2, true)] {
        visitor.pair(&route, &id, attempt);
        {
            let (request, name) = until("request", 15, || host.status().pending);
            assert_eq!(name, "Visitor");
            // Both users compare the same characters.
            let tag = until("comparison", 10, || {
                match visitor.events.try_recv().ok()? {
                    HostClientEvent::PairWaiting(n, tag) if n == attempt => Some(tag),
                    _ => None,
                }
            });
            assert_eq!(host.status().comparison, Some(tag));
            assert!(host.status().devices.is_empty());
            host.call(Request::Review {
                id: request.clone(),
            });
            host.call(if approve {
                Request::Approve { id: request }
            } else {
                Request::Deny { id: request }
            });
        }
        let outcome = visitor.paired(attempt);
        assert!(host.status().pending.is_none());
        assert_eq!(outcome.approved, approve, "{:?}", outcome.reason);
        assert_eq!(outcome.auth_token.is_some(), approve);
        if !approve {
            assert!(host.status().devices.is_empty());
            if discovery {
                // The Host ignores a second prompt that follows too soon.
                std::thread::sleep(Duration::from_millis(8200));
            }
            continue;
        }
        let record = PairedHostRecord {
            host_id: outcome.host_id,
            host_name: outcome.host_name,
            address: route.clone(),
            port: 0,
            cert_fingerprint: outcome.cert_fingerprint,
            auth_token: outcome.auth_token.unwrap(),
            clipboard_enabled: false,
            selected_display_id: None,
            client_id: None,
            wake_interfaces: Vec::new(),
            power_capable: None,
        };
        assert_eq!(record.cert_fingerprint, id);
        watch_reconnect_and_revoke(dir, host, &mut visitor, record, found.as_ref(), port);
        return;
    }
}

fn watch_reconnect_and_revoke(
    dir: &Path,
    host: Host,
    visitor: &mut Visitor,
    mut record: PairedHostRecord,
    found: Option<&Found>,
    port: u16,
) {
    let id = host.id();
    // Pairing includes the terminal and everything else.
    assert!(!host.status().withholds());

    // 3. Watching releases what is held and injects nothing more.
    visitor.connect(&record);
    until("session", 10, || host.status().controller);
    visitor.key(true);
    until("key", 10, || (host.keys() == [true]).then_some(()));
    visitor.control(false);
    until("watching", 10, || host.status().viewing.then_some(()));
    assert_eq!(host.keys(), [true, false], "the held key is released");
    visitor.key(true);
    visitor.key(false);
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(host.keys(), [true, false], "no input while watching");
    assert!(host.status().controller.is_some());
    visitor.control(true);
    until("control", 10, || (!host.status().viewing).then_some(()));
    visitor.key(true);
    visitor.key(false);
    until("keys", 10, || (host.keys().len() == 4).then_some(()));

    // 4. The same port after a restart. The saved route is still right.
    drop(host);
    visitor.gone();
    let host = Host::start(dir, port);
    assert_eq!(host.id(), id);
    visitor.connect(&record);
    until("session", 10, || host.status().controller);

    // 5. Another port. Only discovery can find it, and the record is updated.
    let (host, port) = match found {
        None => (host, port),
        Some(found) => {
            drop(host);
            visitor.gone();
            let next = until("another port", 5, || {
                Some(free_port()).filter(|p| *p != port)
            });
            let host = Host::start(dir, next);
            let routes = visitor.connect(&record).expect("a refreshed route");
            let pairs = PairingStore::new(dir.join("pairs.json"));
            pairs.upsert_host(record.clone(), &pairs.load()).unwrap();
            assert!(routes.apply(&pairs, &mut record).unwrap());
            assert!(has_port(&address(&record.address), next));
            find(found, &id, next);
            (host, next)
        }
    };

    // 6. Revoking ends the session. The old token stays useless afterwards.
    until("session", 10, || host.status().controller);
    let device = host.status().devices.remove(0).id;
    assert!(host.call(Request::Revoke { id: device }).devices.is_empty());
    visitor.gone();
    let refused = |host: &Host| {
        visitor
            .client
            .connect(record.clone(), "legacy".into(), "Visitor".into());
        until("refusal", 15, || match visitor.events.try_recv().ok()? {
            HostClientEvent::Connected { .. } => panic!("a revoked device connected"),
            HostClientEvent::HostError { fatal: true, .. }
            | HostClientEvent::Disconnected { .. } => Some(()),
            _ => None,
        });
        assert!(host.status().controller.is_none());
        visitor.client.disconnect();
    };
    refused(&host);
    drop(host);
    let host = Host::start(dir, port);
    assert!(host.status().devices.is_empty());
    refused(&host);

    // 7. A stopped Host disappears and frees its port.
    if let Some(found) = found {
        // Skip what the earlier restarts announced.
        std::thread::sleep(Duration::from_secs(3));
        let last = std::iter::from_fn(|| found.try_recv().ok())
            .filter_map(Result::ok)
            .filter(|(key, _)| key.to_string() == id)
            .last();
        assert!(last.is_none_or(|(_, host)| host.is_some()), "still running");
    }
    drop(host);
    if let Some(found) = found {
        let start = Instant::now();
        until("removal", 60, || match found.try_recv().ok()? {
            Ok((key, None)) if key.to_string() == id => Some(()),
            _ => None,
        });
        println!("removed after {:?}", start.elapsed());
    }
    TcpListener::bind(("127.0.0.1", port)).unwrap();
    UdpSocket::bind(("127.0.0.1", port)).unwrap();
}
