use deskpane_i18n as tr;
use std::{
    path::PathBuf,
    sync::{Arc, Weak, atomic::{AtomicBool, Ordering}},
    time::Duration,
};

use deskpane_iroh::{
    ALPN, ALPN_V2, Connection, Endpoint, EndpointAddr, EndpointId, PREFIX, RelayMode, RelayUrl, SecretKey,
    device_id, iroh::endpoint::{Builder, presets}, load_secret, mdns, media_transport_config, parse_ticket,
};
use tokio::sync::oneshot;

use super::{
    BoxFuture, ConnectedTransport, HostTransport, TlsTcpTransport, TransportError, TransportTarget,
    directory::Directory,
};
use crate::model::state::TransportKind;

/// How long a dial may take that nobody answers.
const DIAL: Duration = Duration::from_secs(12);

/// Every session gets its own QUIC connection, but connections that are open at
/// the same time share one endpoint. Two endpoints using the same key would
/// compete for this device's single slot on a relay and cut each other off.
#[derive(Clone)]
pub struct IrohTransport {
    key: Key,
    shared: Arc<tokio::sync::Mutex<Vec<(Vec<String>, Weak<SharedEndpoint>)>>>,
    directory: Option<Arc<Directory>>,
    /// The endpoint of a visit stays open between its connections, so the Host
    /// is still reachable at once where the code was exchanged.
    kept: Option<Arc<SharedEndpoint>>,
    #[cfg(test)]
    v6: Arc<std::sync::atomic::AtomicBool>,
    /// How often a saved Host was dialled. One session can need two tries.
    #[cfg(test)]
    pub(crate) tries: Arc<std::sync::atomic::AtomicU64>,
    #[cfg(test)]
    bind: Bind,
}

/// What the system does when a test asks for sockets.
#[cfg(test)]
#[derive(Clone, Copy, Debug, Default)]
pub(crate) enum Bind {
    #[default]
    Works,
    Fails,
    /// It works, but only after this time.
    Takes(Duration),
}

#[derive(Clone)]
enum Key {
    /// The identity of this device for every Host it is paired with.
    Device(PathBuf),
    /// The key of one temporary visit. It is never written anywhere.
    Visit(SecretKey),
}

/// Why a dial failed. Only silence can mean that a saved route is out of date.
enum DialError {
    Silent,
    Identity(String),
    Other(String),
}

impl From<String> for DialError {
    fn from(reason: String) -> Self {
        Self::Other(reason)
    }
}

impl From<&str> for DialError {
    fn from(reason: &str) -> Self {
        Self::Other(reason.into())
    }
}

impl IrohTransport {
    pub fn new(key_path: PathBuf) -> Self {
        Self::with_key(Key::Device(key_path))
    }

    pub fn visit(key: SecretKey) -> Self {
        Self::with_key(Key::Visit(key))
    }

    fn with_key(key: Key) -> Self {
        Self {
            key,
            shared: Default::default(),
            directory: None,
            kept: None,
            #[cfg(test)]
            v6: Default::default(),
            #[cfg(test)]
            tries: Default::default(),
            #[cfg(test)]
            bind: Default::default(),
        }
    }

    #[cfg(test)]
    pub(super) fn binding(mut self, bind: Bind) -> Self {
        self.bind = bind;
        self
    }

    /// From now on this device and its clones have only an IPv6 loopback
    /// address. A test Host has only an IPv4 one, so every path between them
    /// leads through the test.
    #[cfg(test)]
    pub(crate) fn only_v6(mut self) -> Self {
        self.kept = None;
        self.shared.blocking_lock().clear();
        self.v6.store(true, std::sync::atomic::Ordering::SeqCst);
        self
    }

    pub(super) fn keeping(mut self, endpoint: Arc<SharedEndpoint>) -> Self {
        self.kept = Some(endpoint);
        self
    }

    /// Asks `directory` for the relay of a paired Host that does not answer.
    pub fn with_directory(mut self, directory: Arc<Directory>) -> Self {
        self.directory = Some(directory);
        self
    }

    /// First use can block in key protection and `sync_all`. Keep the shared
    /// network workers available for cancellation and existing sessions.
    pub(super) async fn secret(&self) -> Result<SecretKey, String> {
        match &self.key {
            Key::Visit(key) => Ok(key.clone()),
            Key::Device(path) => {
                let path = path.clone();
                tokio::task::spawn_blocking(move || load_secret(&path))
                    .await
                    .map_err(|_| tr::network_error())?
                    .map_err(|e| tr::local_key_read_failed(&e))
            }
        }
    }

    /// The endpoint for these relays, shared with every open connection.
    pub(super) async fn endpoint(&self, addr: &EndpointAddr) -> Result<Arc<SharedEndpoint>, String> {
        if let Some(kept) = &self.kept {
            return Ok(kept.clone());
        }
        let relays: Vec<String> = addr.relay_urls().map(ToString::to_string).collect();
        let mut shared = self.shared.lock().await;
        shared.retain(|(_, endpoint)| endpoint.strong_count() != 0);
        if let Some(endpoint) = shared
            .iter()
            .find(|(key, _)| *key == relays)
            .and_then(|(_, endpoint)| endpoint.upgrade())
        {
            return Ok(endpoint);
        }
        let mode = if relays.is_empty() {
            RelayMode::Disabled
        } else {
            RelayMode::custom(addr.relay_urls().cloned())
        };
        let endpoint = Arc::new(SharedEndpoint(self.bind(mode, None).await?));
        shared.push((relays, Arc::downgrade(&endpoint)));
        Ok(endpoint)
    }

    async fn dial(&self, target: &TransportTarget, relays: &[RelayUrl]) -> Result<ConnectedTransport, DialError> {
        let mut addr = parse_ticket(
            target
                .address
                .strip_prefix(PREFIX)
                .ok_or(tr::ticket_missing())?,
        ).map_err(|_| tr::invalid_ticket())?;
        // Serialized tickets cannot retain the receiving interface index. The live
        // resolver supplies scoped link-local candidates for this machine instead.
        addr.addrs.retain(|a| {
            !matches!(a, deskpane_iroh::iroh::TransportAddr::Ip(
            std::net::SocketAddr::V6(v)
        ) if v.ip().is_unicast_link_local() && v.scope_id() == 0)
        });
        addr.addrs.extend(relays.iter().cloned().map(deskpane_iroh::iroh::TransportAddr::Relay));
        let host_id = addr.id;
        if target.lan_approval && target.expected_fingerprint.is_none() {
            return Err(tr::reselect_discovered().into());
        }
        if let Some(pin) = &target.expected_fingerprint
            && *pin != host_id.to_string()
        {
            return Err(DialError::Identity(tr::host_device_identity_changed().into()));
        }
        // LAN tickets contain only IP routes. Don't wait for WAN connectivity.
        let endpoint = if target.lan_approval {
            Arc::new(SharedEndpoint(self.bind(RelayMode::Disabled, Some(&mut addr)).await?))
        } else {
            self.endpoint(&addr).await?
        };
        // Prefer ALPN v2 (control + media Uni-Streams), falling back transparently to v1 hosts.
        let conn = if target.lan_approval {
            let c = endpoint
                .0
                .connect(addr.clone(), deskpane_iroh::approval::ALPN)
                .await
                .map_err(|_| tr::direct_pairing_unavailable())?;
            if !deskpane_iroh::approval::wait_lan(&c)
                .await
                .is_ok_and(|sa| addr.ip_addrs().any(|a| *a == sa))
            {
                return Err(tr::lan_direct_unverifiable().into());
            }
            c
        } else if let Some(c) = dial_lan_first(&endpoint.0, &addr).await {
            c
        } else {
            match endpoint.0.connect(addr.clone(), ALPN_V2).await {
                Ok(c) => c,
                Err(_) => endpoint
                    .0
                    .connect(addr, ALPN)
                    .await
                    .map_err(|_| DialError::Silent)?,
            }
        };
        let mut guard = EndpointGuard {
            endpoint,
            connection: conn.clone(),
            ending: Default::default(),
            accepted: Vec::new(),
            on_revoked: None,
        };
        if conn.remote_id() != host_id {
            return Err(DialError::Identity(tr::host_identity_unverified().into()));
        }
        if let Some(directory) = &self.directory {
            let confirm = |relay: &RelayUrl| confirm(directory.clone(), conn.clone(), relay.clone());
            guard.accepted = relays.iter().filter_map(confirm).collect();
        }
        let (send, recv) = conn.open_bi().await.map_err(|_| tr::network_error())?;
        let priority = target
            .stream_priority
            .unwrap_or(deskpane_iroh::CONTROL_STREAM_PRIORITY);
        let _ = send.set_priority(priority);
        if priority == deskpane_iroh::FILE_STREAM_PRIORITY {
            deskpane_iroh::configure_file_transfer_stream(&send);
        }
        Ok(ConnectedTransport {
            stream: Box::new(tokio::io::join(recv, send)),
            transport_kind: TransportKind::Iroh,
            peer_fingerprint: conn.remote_id().to_string(),
            endpoint: Some(guard),
            iroh_connection: Some(conn),
        })
    }

    /// Binds and checks the endpoint of a test without connecting anywhere.
    #[cfg(all(test, target_os = "macos"))]
    pub async fn rehearse(&self) -> Endpoint {
        assert!(test_address().is_some());
        self.bind(RelayMode::Disabled, None).await.unwrap()
    }

    pub(super) async fn bind(
        &self,
        mode: RelayMode,
        lan: Option<&mut deskpane_iroh::EndpointAddr>,
    ) -> Result<Endpoint, String> {
        self.try_bind(mode, lan).await?.ok_or_else(|| tr::lan_only().into())
    }

    /// With `lan`, the endpoint has only IPv4 sockets in the networks of these
    /// routes, and the other routes are removed. `None` if no route is local.
    pub(super) async fn try_bind(
        &self,
        mode: RelayMode,
        lan: Option<&mut deskpane_iroh::EndpointAddr>,
    ) -> Result<Option<Endpoint>, String> {
        #[cfg(test)]
        match self.bind {
            Bind::Works => {}
            Bind::Fails => return Err(tr::network_error().into()),
            Bind::Takes(time) => tokio::time::sleep(time).await,
        }
        let secret = self.secret().await?;
        let builder = Endpoint::builder(presets::Minimal)
            .transport_config(media_transport_config())
            .secret_key(secret);
        let builder = deskpane_iroh::confine(builder, mode, 0).map_err(|_| tr::network_error())?;
        let discover = lan.is_none();
        let builder = match lan {
            Some(addr) => {
                let mut routes = addr.clone();
                let bound = tokio::task::spawn_blocking(move || {
                    bind_lan(builder, &mut routes).map(|builder| (builder, routes))
                });
                let Some((builder, routes)) = bound.await.map_err(|_| tr::network_error())? else {
                    return Ok(None);
                };
                *addr = routes;
                builder
            }
            None => builder,
        };
        #[cfg(test)]
        let (builder, discover) = match test_address() {
            Some(ip) => (
                builder.relay_mode(RelayMode::Disabled).clear_ip_transports().bind_addr((ip, 0)).unwrap(),
                false,
            ),
            None => (builder, discover),
        };
        #[cfg(test)]
        let builder = if self.v6.load(std::sync::atomic::Ordering::SeqCst) {
            let ip = std::net::Ipv6Addr::LOCALHOST;
            builder.clear_ip_transports().bind_addr((ip, 0)).unwrap()
        } else {
            builder
        };
        // Reading the network interfaces blocks for more than a second on some
        // Windows computers. Other sessions need the network workers meanwhile.
        let runtime = tokio::runtime::Handle::current();
        let endpoint = tokio::task::spawn_blocking(move || runtime.block_on(builder.bind()))
            .await
            .map_err(|_| tr::network_error())?
            .map_err(|_| tr::network_error())?;
        #[cfg(test)]
        if let Some(ip) = test_address() {
            let sockets = endpoint.bound_sockets();
            assert!(matches!(sockets[..], [socket] if socket.ip() == ip), "{sockets:?}");
            assert!(endpoint.address_lookup().unwrap().is_empty() && !discover);
            assert_eq!(endpoint.addr().relay_urls().count(), 0);
        }
        // The endpoint sends initial packets to known paths immediately, while this resolver
        // contributes IP hints to the same remote state. Only one connection gets a Hello.
        if discover && let Ok(service) = mdns(endpoint.id(), false) {
            endpoint
                .address_lookup()
                .map_err(|_| tr::network_error())?
                .add(service);
        }
        Ok(Some(endpoint))
    }
}

/// The Host may answer over another route first. Its relay counts only once
/// this connection, which the Host's key protects, runs over it as well. It is
/// worth saving once the Host has also accepted the session, which the caller
/// tells through the returned sender.
fn confirm(directory: Arc<Directory>, connection: Connection, relay: RelayUrl) -> Option<oneshot::Sender<()>> {
    use deskpane_iroh::iroh::{TransportAddr, endpoint::Path};
    let id = connection.remote_id();
    if directory.is_accepted(id, &relay) {
        return None;
    }
    let over = |path: &Path<'_>, relay: &RelayUrl| {
        matches!(path.remote_addr(), TransportAddr::Relay(url) if url == relay)
    };
    let (tx, rx) = oneshot::channel();
    let confirmed = connection.paths().iter().any(|path| over(&path, &relay));
    if confirmed {
        directory.answered(id, relay.clone());
    }
    tokio::spawn(async move {
        let wanted = relay.clone();
        // Ends with the connection.
        let path = async {
            confirmed || connection.paths_stream().wait_any(|path| over(path, &wanted)).await.is_some()
        };
        learn(&directory, id, relay, path, rx).await;
    });
    Some(tx)
}

/// Both must happen on one connection, in any order.
async fn learn(
    directory: &Directory,
    id: EndpointId,
    relay: RelayUrl,
    path: impl Future<Output = bool>,
    accepted: oneshot::Receiver<()>,
) {
    if !path.await {
        return;
    }
    directory.answered(id, relay.clone());
    // Without an answer, the Host refused the session or it ended before.
    if accepted.await.is_ok() {
        directory.accepted(id, relay);
    }
}

fn bind_lan(builder: Builder, addr: &mut EndpointAddr) -> Option<Builder> {
    // Tests have only this computer, and `confine` bound its IPv4 address.
    #[cfg(test)]
    if deskpane_iroh::loopback_only() {
        addr.addrs.retain(|a| {
            matches!(a, deskpane_iroh::iroh::TransportAddr::Ip(ip) if ip.is_ipv4() && ip.ip().is_loopback())
        });
        return (!addr.addrs.is_empty()).then_some(builder);
    }
    deskpane_iroh::approval::bind_lan(builder, addr)
}

/// The only address that a test with another computer uses, without relays or
/// discovery. Loopback stays the rule for all other tests.
#[cfg(test)]
fn test_address() -> Option<std::net::Ipv4Addr> {
    let ip = std::env::var("DESKPANE_TEST_ADDRESS").ok()?.parse().unwrap();
    assert!(std::net::Ipv4Addr::is_private(&ip) && !deskpane_iroh::loopback_only());
    Some(ip)
}

/// A ticket may list VPN or routed addresses next to the LAN one, and the first to
/// answer would carry the session. Give the LAN address a short head start.
async fn dial_lan_first(endpoint: &Endpoint, addr: &deskpane_iroh::EndpointAddr) -> Option<Connection> {
    let lan = tokio::time::timeout(
        Duration::from_millis(150),
        deskpane_iroh::pcm::preferred(addr.clone()),
    )
    .await
    .ok()??;
    tokio::time::timeout(Duration::from_millis(350), async {
        let c = endpoint.connect(lan, ALPN_V2).await.ok()?;
        if deskpane_iroh::approval::wait_direct(&c).await.is_ok() {
            return Some(c);
        }
        // Only the relay answered. Dial every address instead.
        c.close(0u32.into(), b"lan unavailable");
        None
    })
    .await
    .ok()?
}

/// Ends a dial that nobody answers. The flag tells whether to try another way.
async fn in_time<T>(
    wait: Duration,
    dial: impl Future<Output = Result<T, DialError>>,
) -> Result<T, (bool, TransportError)> {
    match tokio::time::timeout(wait, dial).await {
        Err(_) => Err((true, TransportError::Timeout {
            endpoint: tr::remote_host().into(),
            timeout_secs: wait.as_secs(),
        })),
        Ok(result) => result.map_err(|err| match err {
            DialError::Silent => (true, TransportError::Iroh(tr::network_error().into())),
            DialError::Identity(reason) => (false, TransportError::IrohIdentity(reason)),
            DialError::Other(reason) => (false, TransportError::Iroh(reason)),
        }),
    }
}

/// Dials, and asks for another route in the last third of the same wait. So a
/// dial that is answered soon asks nothing, and one without an answer does not
/// take longer because of the question. `ask` tells when its answer arrived. One
/// that came too late is for the next dial, also if both are seen at once.
async fn dial_and_ask<T, R>(
    wait: Duration,
    dial: impl Future<Output = Result<T, DialError>>,
    ask: impl Future<Output = Option<(R, tokio::time::Instant)>>,
) -> Result<T, (Option<R>, TransportError)> {
    let end = tokio::time::Instant::now() + wait;
    let quiet = tokio::time::sleep(wait * 2 / 3);
    let dial = in_time(wait, dial);
    tokio::pin!(quiet, dial, ask);
    let (mut asking, mut route) = (false, None);
    let error = loop {
        tokio::select! {
            biased;
            result = &mut dial => match result {
                Ok(done) => return Ok(done),
                Err((false, error)) => return Err((None, error)),
                Err((true, error)) => break error,
            },
            () = &mut quiet, if !asking => asking = true,
            found = &mut ask, if asking && route.is_none() => route = Some(found),
        }
    };
    let route = match route {
        Some(route) => route,
        None => tokio::time::timeout_at(end, ask).await.ok().flatten(),
    };
    let in_time = route.filter(|(_, arrived)| *arrived <= end).map(|(route, _)| route);
    Err((in_time, error))
}

/// Dials a saved Host over its saved routes. It may have moved to another relay
/// since. The first connection that found it there tells all later ones, and
/// the directory may name another one if the user wants this Host.
async fn dial_routes<T, D: Future<Output = Result<T, DialError>>>(
    wait: Duration,
    known: &EndpointAddr,
    directory: &Arc<Directory>,
    wanted: bool,
    dial: impl Fn(Vec<RelayUrl>) -> D,
) -> Result<T, TransportError> {
    let is_new = |relay: &RelayUrl| known.relay_urls().all(|url| url != relay);
    let mut relays: Vec<_> = directory.route(known.id).into_iter().filter(is_new).collect();
    // An answer that came too late for the last dial does not wait for the end
    // of this one.
    let named = directory.named(known.id).filter(|relay| wanted && is_new(relay));
    relays.extend(named.filter(|relay| !relays.contains(relay)));
    let ask = async {
        match wanted {
            true => directory.paired(known.id).await,
            false => None,
        }
    };
    match dial_and_ask(wait, dial(relays.clone()), ask).await {
        Ok(done) => Ok(done),
        Err((Some(relay), _)) if is_new(&relay) && !relays.contains(&relay) => {
            relays.push(relay);
            in_time(wait, dial(relays)).await.map_err(|(_, error)| error)
        }
        Err((_, error)) => Err(error),
    }
}

impl HostTransport for IrohTransport {
    fn name(&self) -> &'static str {
        "QUIC"
    }

    fn connect<'a>(
        &'a self,
        target: &'a TransportTarget,
    ) -> BoxFuture<'a, Result<ConnectedTransport, TransportError>> {
        Box::pin(async move {
            let wait = target.connect_timeout.max(DIAL);
            let dial = |relays: Vec<RelayUrl>| async move {
                #[cfg(test)]
                self.tries.fetch_add(1, Ordering::SeqCst);
                self.dial(target, &relays).await
            };
            let known = target.address.strip_prefix(PREFIX).and_then(|t| parse_ticket(t).ok());
            match (known, &self.directory) {
                (Some(known), Some(directory)) => {
                    dial_routes(wait, &known, directory, target.wanted, dial).await
                }
                _ => in_time(wait, dial(Vec::new())).await.map_err(|(_, error)| error),
            }
        })
    }
}

pub struct DeskPaneTransport(pub IrohTransport);

impl HostTransport for DeskPaneTransport {
    fn name(&self) -> &'static str {
        "DeskPane"
    }

    fn connect<'a>(
        &'a self,
        target: &'a TransportTarget,
    ) -> BoxFuture<'a, Result<ConnectedTransport, TransportError>> {
        if target.address.starts_with(PREFIX) {
            self.0.connect(target)
        } else {
            TlsTcpTransport.connect(target)
        }
    }
}

/// Ends this session's connection when dropped, and only this one.
pub struct EndpointGuard {
    endpoint: Arc<SharedEndpoint>,
    connection: Connection,
    /// Set when the user gives up a visit, not only its connection.
    pub(super) ending: Arc<AtomicBool>,
    accepted: Vec<oneshot::Sender<()>>,
    pub(super) on_revoked: Option<Box<dyn FnOnce() + Send + Sync>>,
}

impl EndpointGuard {
    /// The Host has sent its Welcome on this connection.
    pub(crate) fn accepted(&mut self) {
        for accepted in self.accepted.drain(..) {
            let _ = accepted.send(());
        }
    }
}

impl Drop for EndpointGuard {
    fn drop(&mut self) {
        // A QUIC close may overtake the final control-stream error.
        if let Some(deskpane_iroh::iroh::endpoint::ConnectionError::ApplicationClosed(close)) =
            self.connection.close_reason()
            && close.reason == b"revoked".as_slice()
            && let Some(revoked) = self.on_revoked.take()
        {
            revoked();
        }
        let code = if self.ending.load(Ordering::SeqCst) {
            deskpane_protocol::session_key::END_CODE
        } else {
            0
        };
        self.connection.close(code.into(), b"session ended");
    }
}

/// Let QUIC deliver the connection close before releasing the UDP sockets.
/// Otherwise the Host can keep the session busy until its heartbeat expires.
pub(super) struct SharedEndpoint(pub(super) Endpoint);

impl Drop for SharedEndpoint {
    fn drop(&mut self) {
        let runtime = tokio::runtime::Handle::try_current()
            .unwrap_or_else(|_| super::client::shared_runtime().handle().clone());
        let endpoint = self.0.clone();
        runtime.spawn(async move { endpoint.close().await });
    }
}

impl ConnectedTransport {
    pub fn client_id(&self, legacy: String) -> String {
        self.endpoint
            .as_ref()
            .map(|ep| device_id(ep.endpoint.0.id()))
            .unwrap_or(legacy)
    }
}

pub type DiscoveryUpdate =
    Result<(deskpane_iroh::EndpointId, Option<deskpane_iroh::LanHost>), String>;

/// The multicast browser runs only while the main window holds the receiver.
pub fn discover() -> async_channel::Receiver<DiscoveryUpdate> {
    let (tx, rx) = async_channel::bounded(128);
    super::client::shared_runtime().spawn(async move {
        tokio::select! {
            _ = tx.closed() => {}
            result = deskpane_iroh::browse(|id, host| {
                let _ = tx.try_send(Ok((id, host)));
            }) => {
                if let Err(e) = result {
                    let _ = tx.try_send(Err(e));
                }
            }
        }
    });
    rx
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The scenarios with a lost network wait for the real end of a dial. This
    /// is when that is, to the millisecond.
    #[tokio::test(start_paused = true)]
    async fn a_dial_without_an_answer_ends_after_12_seconds() {
        let start = tokio::time::Instant::now();
        let silent = in_time(DIAL, std::future::pending::<Result<(), DialError>>()).await;
        assert!(matches!(silent, Err((true, TransportError::Timeout { timeout_secs: 12, .. }))));
        assert_eq!(start.elapsed(), Duration::from_secs(12));
        let late = async {
            tokio::time::sleep(DIAL - Duration::from_millis(1)).await;
            Ok(())
        };
        assert!(in_time(DIAL, late).await.is_ok());
    }

    /// When the dial is answered and how, when the directory answers after it
    /// was asked, and then: when it was asked, when all ended, and the route.
    #[tokio::test(start_paused = true)]
    async fn a_question_for_the_route_never_makes_a_dial_longer() {
        use tokio::time::{Instant, sleep};
        type Answer = Option<Result<(), DialError>>;
        let never = u64::MAX;
        for (dial, answer, asked, ended, route) in [
            // An answer within 8 seconds asks nothing.
            (Some((1, Ok(()))), 0, None, 1, None),
            (Some((7, Ok(()))), 0, None, 7, None),
            (Some((9, Ok(()))), never, Some(8), 9, None),
            (Some((9, Ok(()))), 0, Some(8), 9, None),
            // Nor does a Host that refuses.
            (Some((1, Err(DialError::Other("no".into())))), 0, None, 1, None),
            // Without any answer the dial takes its 12 seconds.
            (None, 0, Some(8), 12, Some("route")),
            (None, 3, Some(8), 12, Some("route")),
            (None, 5, Some(8), 12, None),
            (None, never, Some(8), 12, None),
            // The system knows at once that there is no network.
            (Some((1, Err(DialError::Silent))), 2, Some(1), 3, Some("route")),
            (Some((1, Err(DialError::Silent))), never, Some(1), 12, None),
        ] {
            let (start, at) = (Instant::now(), std::cell::Cell::new(None));
            let (after, result): (_, Answer) = dial.map_or((0, None), |(after, result)| (after, Some(result)));
            let good = matches!(result, Some(Ok(())));
            let dial = async {
                sleep(Duration::from_secs(after)).await;
                match result {
                    Some(result) => result,
                    None => std::future::pending().await,
                }
            };
            let ask = async {
                at.set(Some(start.elapsed().as_secs()));
                match answer == never {
                    true => std::future::pending().await,
                    false => sleep(Duration::from_secs(answer)).await,
                }
                Some(("route", Instant::now()))
            };
            let result = dial_and_ask(DIAL, dial, ask).await;
            let row = format!("{after} {good} {answer}");
            assert_eq!(result.is_ok(), good, "{row}");
            assert_eq!(result.err().and_then(|(route, _)| route), route, "{row}");
            assert_eq!((at.get(), start.elapsed()), (asked, Duration::from_secs(ended)), "{row}");
        }
    }

    const SECOND: Duration = Duration::from_secs(1);

    /// A Host that was saved with one relay and answers only over `at`.
    struct Moved {
        known: EndpointAddr,
        at: RelayUrl,
        directory: Arc<Directory>,
        dials: std::cell::RefCell<Vec<Vec<RelayUrl>>>,
    }

    impl Moved {
        fn new(directory: &str) -> Self {
            let id = SecretKey::generate().public();
            Self {
                known: EndpointAddr::new(id).with_relay_url(relay("old")),
                at: relay("new"),
                directory: Arc::new(Directory::new(directory)),
                dials: Default::default(),
            }
        }

        async fn dial(&self, wanted: bool) -> bool {
            let dial = |relays: Vec<RelayUrl>| async move {
                let found = relays.contains(&self.at);
                self.dials.borrow_mut().push(relays);
                if found { Ok(()) } else { std::future::pending().await }
            };
            dial_routes(DIAL, &self.known, &self.directory, wanted, dial).await.is_ok()
        }

        /// The new relays of each dial since the last call.
        fn dials(&self) -> Vec<Vec<RelayUrl>> {
            self.dials.take()
        }
    }

    fn relay(name: &str) -> RelayUrl {
        format!("https://{name}.example.org").parse().unwrap()
    }

    /// What `dial` gives if it is polled now, however late that is.
    async fn poll<T>(dial: std::pin::Pin<&mut impl Future<Output = T>>) -> Option<T> {
        tokio::select! {
            biased;
            result = dial => Some(result),
            () = std::future::ready(()) => None,
        }
    }

    #[tokio::test(start_paused = true)]
    async fn an_answer_after_the_dial_joins_the_next_one() {
        let host = Moved::new("off");
        let (id, new) = (host.known.id, host.at.clone());
        let answer = host.directory.ask_the_test(id);
        let start = tokio::time::Instant::now();
        assert!(!host.dial(true).await);
        assert_eq!((start.elapsed(), host.dials()), (DIAL, vec![vec![]]));
        answer(Some(new.clone()));
        // Whoever does not want this Host now does not use it either.
        assert!(!host.dial(false).await);
        assert_eq!(host.dials(), [vec![]]);
        let start = tokio::time::Instant::now();
        assert!(host.dial(true).await);
        assert_eq!((start.elapsed(), host.dials()), (Duration::ZERO, vec![vec![new.clone()]]));
        // Only the Host itself makes it a route.
        assert!(host.directory.route(id).is_none());
        // It stays beside a route over which the Host has answered before.
        host.directory.answered(id, relay("earlier"));
        assert!(host.dial(true).await);
        assert_eq!(host.dials(), [[relay("earlier"), new.clone()]]);
        host.directory.answered(id, new.clone());
        assert!(host.dial(true).await);
        assert_eq!(host.dials(), [[new]]);
    }

    #[tokio::test(start_paused = true)]
    async fn an_answer_in_time_makes_a_second_dial_only_for_a_new_relay() {
        for (named, tries) in [(Some("new"), 2), (Some("elsewhere"), 2), (Some("old"), 1), (None, 1)] {
            let host = Moved::new("off");
            let named = named.map(relay);
            let answer = host.directory.ask_the_test(host.known.id);
            let start = tokio::time::Instant::now();
            let (found, ()) = tokio::join!(host.dial(true), async {
                tokio::time::sleep(9 * SECOND).await;
                answer(named.clone());
            });
            assert_eq!(found, named == Some(relay("new")), "{named:?}");
            assert_eq!(host.dials().len(), tries, "{named:?}");
            let silent = if found { 1 } else { tries as u32 };
            assert_eq!(start.elapsed(), silent * DIAL, "{named:?}");
            // The next dial has nothing new to try after its own end.
            let start = tokio::time::Instant::now();
            assert_eq!(host.dial(true).await, found, "{named:?}");
            assert_eq!(host.dials().len(), 1, "{named:?}");
            assert_eq!(start.elapsed(), if found { Duration::ZERO } else { DIAL }, "{named:?}");
        }
    }

    /// A busy computer looks at the dial again only after the moment that was
    /// due, at 8 or at 12 seconds.
    #[tokio::test(start_paused = true)]
    async fn a_dial_that_is_polled_late_neither_asks_nor_fails_without_need() {
        // The Host answers at the first moment, and nobody looks before the second.
        for (answered, polled) in [(7_900, 8_500), (11_900, 12_500), (7_900, 12_500)] {
            // Nobody listens there. It only tells whether it would be asked.
            let directory = Arc::new(Directory::new("http://127.0.0.1:1"));
            let known = EndpointAddr::new(SecretKey::generate().public());
            let dial = |_| async move {
                tokio::time::sleep(Duration::from_millis(answered)).await;
                Ok(())
            };
            let mut dial = std::pin::pin!(dial_routes(DIAL, &known, &directory, true, dial));
            assert!(poll(dial.as_mut()).await.is_none());
            tokio::time::advance(Duration::from_millis(polled)).await;
            assert!(poll(dial).await.unwrap().is_ok(), "{answered} {polled}");
            assert!(!directory.is_asking(known.id), "{answered} {polled}");
        }
        // The directory answers in time or too late, with or without a look
        // after 8 seconds. Nobody looks between that and 12.5 seconds.
        for (looks, answered, named, tries) in [
            (true, 11_900, "new", 2),
            (false, 11_900, "new", 2),
            (true, 12_000, "new", 2),
            (true, 12_100, "new", 1),
            (false, 12_100, "new", 1),
            (true, 11_900, "old", 1),
            (false, 11_900, "old", 1),
            (true, 12_100, "old", 1),
            (false, 12_100, "old", 1),
        ] {
            let row = format!("{looks} {answered} {named}");
            let host = Moved::new("off");
            let answer = host.directory.ask_the_test(host.known.id);
            let mut dial = Box::pin(host.dial(true));
            assert!(poll(dial.as_mut()).await.is_none());
            tokio::time::advance(Duration::from_millis(8_500)).await;
            assert!(!looks || poll(dial.as_mut()).await.is_none());
            tokio::time::advance(Duration::from_millis(answered - 8_500)).await;
            answer(Some(relay(named)));
            tokio::time::advance(Duration::from_millis(12_500 - answered)).await;
            assert_eq!(poll(dial.as_mut()).await, Some(tries == 2), "{row}");
            drop(dial);
            assert_eq!(host.dials().len(), tries, "{row}");
            // The next silent dial uses it, and only once.
            let found = named == "new";
            assert_eq!(host.dial(true).await, found, "{row}");
            let expected = if found { vec![relay(named)] } else { vec![] };
            assert_eq!(host.dials(), [expected], "{row}");
        }
        // Without an answer the late look is the end, and the question goes on.
        let host = Moved::new("http://127.0.0.1:1");
        let mut dial = std::pin::pin!(host.dial(true));
        assert!(poll(dial.as_mut()).await.is_none());
        tokio::time::advance(Duration::from_millis(12_500)).await;
        assert_eq!(poll(dial).await, Some(false));
        assert!(host.directory.is_asking(host.known.id));
    }

    /// The whole `connect` with its sockets, and no Host at the saved address.
    #[tokio::test(start_paused = true)]
    async fn a_connect_without_an_answer_ends_after_12_seconds() {
        let dir = tempfile::tempdir().unwrap();
        let mute = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        for base in ["off".to_owned(), format!("http://{}", mute.local_addr().unwrap())] {
            let directory = Arc::new(Directory::new(&base));
            let device = IrohTransport::new(dir.path().join("key")).with_directory(directory.clone());
            let id = SecretKey::generate().public();
            let gone = EndpointAddr::new(id).with_ip_addr(([127, 0, 0, 1], 1).into());
            let ticket = deskpane_iroh::EndpointTicket::new(gone);
            let mut target = TransportTarget::new(format!("{PREFIX}{ticket}"), 0, Some(id.to_string()));
            target.wanted = true;
            let start = tokio::time::Instant::now();
            assert!(device.connect(&target).await.is_err());
            let lasted = start.elapsed();
            assert!(lasted >= DIAL && lasted < DIAL + SECOND / 10, "{base} {lasted:?}");
            assert_eq!(device.tries.load(Ordering::SeqCst), 1, "{base}");
        }
    }

    /// Also when the dial ended before the directory said that it wants a pause.
    #[tokio::test]
    async fn dials_keep_the_pause_that_the_directory_asks_for() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let limited = "HTTP/1.1 429 X\r\nRetry-After: 600\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
        for given_up in [false, true] {
            let server = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
            let directory = Arc::new(Directory::new(&format!("http://{}", server.local_addr().unwrap())));
            let dial = async |wait| {
                let silent = async { Err::<(), _>(DialError::Silent) };
                let id = SecretKey::generate().public();
                let (route, _) = dial_and_ask(wait, silent, directory.paired(id)).await.unwrap_err();
                assert!(route.is_none());
            };
            let limit = Duration::from_secs(10);
            let answer = async || {
                let answer = async {
                    let (mut stream, _) = server.accept().await.unwrap();
                    let _ = stream.read(&mut [0; 2048]).await;
                    stream.write_all(limited.as_bytes()).await.unwrap();
                    stream
                };
                tokio::time::timeout(limit, answer).await.expect("the directory was not asked")
            };
            // Without the header it would be 15 seconds.
            let paused = || {
                let left = directory.pause_left();
                left > Duration::from_secs(590) && left <= Duration::from_secs(600)
            };
            if given_up {
                dial(Duration::from_millis(1)).await;
                let _stream = answer().await;
                tokio::time::timeout(limit, async {
                    while !paused() {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                })
                .await
                .expect("the pause was not kept");
            } else {
                tokio::join!(dial(DIAL), answer());
                assert!(paused(), "{:?}", directory.pause_left());
            }
            // Neither this Host nor another one is asked for now.
            for _ in 0..3 {
                dial(DIAL).await;
            }
            let more = tokio::time::timeout(Duration::from_millis(200), server.accept()).await;
            assert!(more.is_err(), "{given_up}");
        }
    }

    #[tokio::test]
    async fn a_relay_is_saved_after_its_path_and_a_welcome_in_any_order() {
        let id = SecretKey::generate().public();
        let relay: RelayUrl = "https://relay.example.org".parse().unwrap();
        // What happens on the connection, in this order.
        for (events, routes, saved) in [
            (["path", "welcome"], 1, 1),
            (["welcome", "path"], 1, 1),
            // Refused or ended before the Welcome.
            (["path", "end"], 1, 0),
            (["end", ""], 0, 0),
            (["welcome", "end"], 0, 0),
        ] {
            let directory = Directory::new("off");
            let learned = directory.learned();
            let ((path, confirmed), (accepted, welcome)) = (oneshot::channel(), oneshot::channel());
            let (mut path, mut accepted) = (Some(path), Some(accepted));
            let path_seen = async { confirmed.await.is_ok() };
            let mut task = Box::pin(learn(&directory, id, relay.clone(), path_seen, welcome));
            let mut done = false;
            for event in events {
                assert!(learned.is_empty(), "{events:?}");
                match event {
                    "path" => path.take().unwrap().send(()).unwrap(),
                    "welcome" => accepted.take().unwrap().send(()).unwrap(),
                    // The session drops its end with the connection.
                    _ => drop((path.take(), accepted.take())),
                }
                tokio::select! {
                    biased;
                    () = &mut task, if !done => done = true,
                    () = std::future::ready(()) => {}
                }
            }
            assert!(done, "{events:?}");
            assert_eq!(directory.route(id).iter().count(), routes, "{events:?}");
            assert_eq!(learned.len(), saved, "{events:?}");
            // Another connection over the same relay has nothing new to tell.
            directory.accepted(id, relay.clone());
            assert_eq!(learned.len(), 1);
        }
    }
}
