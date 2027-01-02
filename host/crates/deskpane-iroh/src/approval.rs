// Opt-in ALPN, no fallback to the code protocol. The comparison words and
// proof are disjoint parts of a TLS exporter on this authenticated connection.
use crate::{interfaces, iroh::TransportAddr, Connection};
use deskpane_i18n as tr;
use iroh::endpoint::{Builder, LocalTransportAddr};
use n0_future::StreamExt;
use std::{
    net::{IpAddr, SocketAddr},
    time::{Duration, Instant},
};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
pub const ALPN: &[u8] = b"deskpane/lan-approval/1";

/// Keep the approval endpoint off unrelated interfaces. Ordinary sessions
/// still use the full ticket, including any relay and routed addresses.
pub fn bind_lan(builder: Builder, addr: &mut crate::EndpointAddr) -> Option<Builder> {
    if crate::loopback_only() {
        return None;
    }
    let networks: Vec<_> = interfaces::networks().collect();
    let mut sources = std::collections::BTreeSet::new();
    addr.addrs.retain(|route| {
        let TransportAddr::Ip(peer) = route else {
            return false;
        };
        let Some((net, _)) = interfaces::source(*peer, &networks, false) else {
            return false;
        };
        sources.insert(net);
        true
    });
    if sources.is_empty() {
        return None;
    }
    let mut builder = builder.clear_ip_transports();
    for net in sources {
        let opts = crate::BindOpts::default().set_prefix_len(net.prefix_len());
        builder = builder.bind_addr_with_opts((net.addr(), 0), opts).ok()?;
    }
    Some(builder)
}

/// Only this pre-review response permits one fresh dial. A path shared with
/// a draining connection may never become selected on the new connection.
pub const ROUTE_PENDING: &str = "pairing_route_pending";
pub const ROUTE_CHANGED: &str = "pairing_route_changed";
pub const ROUTE_INVALID: &str = "pairing_route_invalid";
pub const REQUEST_INVALID: &str = "pairing_request_invalid";
pub const RESPONSE_DRAIN: std::time::Duration = std::time::Duration::from_secs(3);

fn selected<'a>(
    mut paths: impl Iterator<Item = (bool, bool, &'a TransportAddr)>,
) -> Result<SocketAddr, &'static str> {
    match paths.find(|(chosen, closed, _)| *chosen && !*closed) {
        Some((_, _, TransportAddr::Ip(addr))) => Ok(*addr),
        Some(_) => Err(ROUTE_INVALID),
        None => Err(ROUTE_PENDING),
    }
}

// iroh 1.x snapshots only hold open paths, so nothing in them is closed.
fn selection(snapshot: &iroh::endpoint::PathList<'_>) -> Result<SocketAddr, &'static str> {
    let paths: Vec<_> = snapshot
        .iter()
        .map(|p| (p.is_selected(), p.remote_addr().clone()))
        .collect();
    selected(paths.iter().map(|(chosen, addr)| (*chosen, false, addr)))
}

/// Whether both ends of a TCP connection are in one physical network, by the
/// same rules as a selected QUIC path.
pub fn tcp_in_lan(local: SocketAddr, peer: SocketAddr) -> bool {
    let peer = SocketAddr::new(peer.ip().to_canonical(), peer.port());
    if !candidate(peer) {
        return false;
    }
    let nets: Vec<_> = interfaces::networks().collect();
    interfaces::source(peer, &nets, true)
        .is_some_and(|(net, _)| local.ip().to_canonical() == IpAddr::V4(net.addr()))
}

/// Wait for selection on *this* connection. Never promote an open IP candidate
/// to a selected path. A selected relay is a terminal failure, not a fallback.
pub async fn wait_direct(c: &Connection) -> Result<SocketAddr, &'static str> {
    let mut paths = c.paths_stream();
    // Leave time for the previous response's bounded ACK drain and notification.
    let deadline = RESPONSE_DRAIN + std::time::Duration::from_secs(1);
    tokio::time::timeout(deadline, async {
        loop {
            let snapshot = paths.next().await.ok_or(ROUTE_CHANGED)?;
            match selection(&snapshot) {
                Err(ROUTE_PENDING) => {}
                result => return result,
            }
        }
    })
    .await
    .unwrap_or(Err(ROUTE_PENDING))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VerifiedPath {
    connection: usize,
    path: iroh::endpoint::PathId,
    peer: SocketAddr,
    local: IpAddr,
    index: u32,
}

fn current(c: &Connection) -> Option<(SocketAddr, IpAddr, iroh::endpoint::PathId)> {
    let paths = c.paths();
    let path = paths.iter().find(|p| p.is_selected())?;
    match (path.remote_addr(), path.local_addr()) {
        (TransportAddr::Ip(peer), LocalTransportAddr::Ip(Some(local))) => {
            Some((*peer, *local, path.id()))
        }
        _ => None,
    }
}

/// Only the selected path can authorize a request. Re-read it after the
/// interface lookup and require the local address reported by QUIC.
pub fn verified_path(c: &Connection) -> Option<VerifiedPath> {
    probe(c, true)
}

fn candidate(peer: SocketAddr) -> bool {
    matches!(peer.ip(), IpAddr::V4(ip) if ip.is_private())
}

fn probe(c: &Connection, neighbor: bool) -> Option<VerifiedPath> {
    let (peer, local, path) = current(c)?;
    if !candidate(peer) {
        return None;
    }
    let nets: Vec<_> = interfaces::networks().collect();
    let (net, index) = interfaces::source(peer, &nets, neighbor)?;
    if local.to_canonical() != IpAddr::V4(net.addr())
        || current(c) != Some((peer, local, path))
        || c.close_reason().is_some()
    {
        return None;
    }
    Some(VerifiedPath {
        connection: c.stable_id(),
        path,
        peer,
        local,
        index,
    })
}

impl VerifiedPath {
    pub fn peer(self) -> SocketAddr {
        self.peer
    }
}

// Only retry an empty selection. Never wait for a closed connection, relay,
// different route or unresolved neighbour to become eligible for approval.
pub fn approval_path(c: &Connection, previous: Option<VerifiedPath>) -> Option<VerifiedPath> {
    retry_empty(previous, || {
        if c.close_reason().is_some() {
            return Err(());
        }
        if !c.paths().iter().any(|p| p.is_selected()) {
            return Ok(None);
        }
        verified_path(c).map(Some).ok_or(())
    })
}

fn retry_empty<T: Copy + Eq>(
    previous: Option<T>,
    mut sample: impl FnMut() -> Result<Option<T>, ()>,
) -> Option<T> {
    if let Some(path) = sample().ok()? {
        return Some(path);
    }
    let expected = previous?;
    for _ in 0..2 {
        std::thread::sleep(Duration::from_millis(5));
        if let Some(path) = sample().ok()? {
            return (path == expected).then_some(path);
        }
    }
    None
}

pub fn verified(c: &Connection) -> Option<SocketAddr> {
    verified_path(c).map(|v| v.peer)
}

const GRACE: Duration = Duration::from_secs(3);

/// Give initial path selection a bounded chance to settle before review.
pub async fn wait_lan(c: &Connection) -> Result<SocketAddr, &'static str> {
    let mut paths = c.paths_stream();
    let mut reason = ROUTE_PENDING;
    let mut next_probe = tokio::time::Instant::now();
    tokio::time::timeout(RESPONSE_DRAIN + Duration::from_secs(1), async {
        loop {
            match selection(&c.paths()) {
                Err(ROUTE_PENDING) => {}
                Ok(peer) if candidate(peer) => {
                    reason = ROUTE_INVALID;
                    if tokio::time::Instant::now() >= next_probe {
                        if let Some(peer) = verified(c) {
                            return Ok(peer);
                        }
                        next_probe = tokio::time::Instant::now() + Duration::from_millis(250);
                    }
                }
                _ => return Err(ROUTE_INVALID),
            }
            // Neighbour resolution can finish without a new QUIC path event.
            tokio::select! {
                _ = c.closed() => return Err(ROUTE_CHANGED),
                snapshot = paths.next() => if snapshot.is_none() { return Err(ROUTE_CHANGED); },
                _ = tokio::time::sleep(Duration::from_millis(250)) => {}
            }
        }
    })
    .await
    .unwrap_or(Err(reason))
}

#[derive(Debug, PartialEq, Eq)]
pub enum ReviewEnd {
    Closed,
    Lost,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub enum ReplyPath {
    #[default]
    Verified,
    Empty,
    NeighborPending,
    Changed,
}

#[derive(Default)]
pub struct Review {
    deadline: Option<Instant>,
    gaps: u8,
    last: Option<VerifiedPath>,
    reply: ReplyPath,
}

impl Review {
    // Waiting is allowed during an outage. Approving is never allowed.
    fn lost(&mut self, now: Instant, selected_lan: Option<SocketAddr>) -> bool {
        if self.deadline.is_some_and(|end| now >= end) {
            return true;
        }
        if selected_lan.is_some() {
            self.deadline = None;
        } else if self.deadline.is_none() {
            self.gaps += 1;
            self.deadline = Some(now + GRACE);
        }
        self.gaps > 3
    }
}

impl Review {
    pub fn client(initial: VerifiedPath) -> Self {
        Self {
            last: Some(initial),
            ..Self::default()
        }
    }

    pub fn reply_path(&self) -> &ReplyPath {
        &self.reply
    }

    // Record evidence while waiting. An empty snapshot is not evidence of
    // migration. A neighbor refresh is benign only on the same direct route.
    fn observe(
        &mut self,
        verified: Option<VerifiedPath>,
        route: Option<VerifiedPath>,
        empty: bool,
    ) {
        if let Some(path) = verified {
            self.last = Some(path);
            self.reply = ReplyPath::Verified;
        } else if self.reply != ReplyPath::Changed {
            self.reply = if empty {
                ReplyPath::Empty
            } else if route.is_some() && route == self.last {
                ReplyPath::NeighborPending
            } else {
                ReplyPath::Changed
            };
        }
    }

    pub async fn watch(&mut self, c: &Connection) -> ReviewEnd {
        self.watch_with(c, verified_path).await
    }

    async fn watch_with(
        &mut self,
        c: &Connection,
        sample: impl Fn(&Connection) -> Option<VerifiedPath>,
    ) -> ReviewEnd {
        let mut paths = c.paths_stream();
        loop {
            tokio::select! {
                _ = c.closed() => return ReviewEnd::Closed,
                snapshot = paths.next() => if snapshot.is_none() { return ReviewEnd::Closed; },
                _ = tokio::time::sleep(Duration::from_millis(500)) => {}
            }
            let path = sample(c);
            // The timer can win the select even when closure is ready.
            // Never charge a normal close against the review's gap budget.
            if c.close_reason().is_some() {
                return ReviewEnd::Closed;
            }
            if self.lost(Instant::now(), path.map(VerifiedPath::peer)) {
                return ReviewEnd::Lost;
            }
            if self.last.is_some() {
                let empty = !c.paths().iter().any(|p| p.is_selected());
                let route = if path.is_none() && !empty {
                    probe(c, false)
                } else {
                    None
                };
                if c.close_reason().is_some() {
                    return ReviewEnd::Closed;
                }
                self.observe(path, route, empty);
            }
        }
    }
}

pub async fn path_lost(c: &Connection) -> ReviewEnd {
    Review::default().watch(c).await
}

pub fn direct(c: &Connection) -> Option<SocketAddr> {
    selection(&c.paths()).ok()
}
fn binding(c: &Connection) -> Option<([u8; 32], String)> {
    if c.alpn() != ALPN {
        return None;
    }
    let mut b = [0u8; 36];
    c.export_keying_material(&mut b, b"EXPORTER-DeskPane-LAN-approval-v1", b"request")
        .ok()?;
    Some((
        b[..32].try_into().ok()?,
        format!("{:02X}{:02X} {:02X}{:02X}", b[32], b[33], b[34], b[35]),
    ))
}
pub async fn send<W: AsyncWrite + Unpin>(
    w: &mut W,
    c: &Connection,
    name: &str,
) -> Result<String, &'static str> {
    let (proof, tag) = binding(c).ok_or(tr::pair_protocol())?;
    let name: String = name.chars().filter(|v| !v.is_control()).take(48).collect();
    if name.trim().is_empty() {
        return Err(tr::empty_device_name());
    }
    let mut frame = Vec::from(proof);
    frame.push(name.len() as u8);
    frame.extend_from_slice(name.as_bytes());
    w.write_all(&frame)
        .await
        .map_err(|_| tr::request_failed())?;
    Ok(tag)
}
pub async fn receive<R: AsyncRead + Unpin>(r: &mut R, c: &Connection) -> Option<(String, String)> {
    let (expected, tag) = binding(c)?;
    let mut proof = [0; 32];
    r.read_exact(&mut proof).await.ok()?;
    if proof != expected {
        return None;
    }
    let n = r.read_u8().await.ok()? as usize;
    if !(1..=192).contains(&n) {
        return None;
    }
    let mut bytes = vec![0; n];
    r.read_exact(&mut bytes).await.ok()?;
    let name = String::from_utf8(bytes).ok()?;
    if name.trim().is_empty() || name.chars().count() > 48 || name.chars().any(char::is_control) {
        return None;
    }
    Some((name, tag))
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn review_survives_lan_migration() {
        let first = "192.168.10.5:40000".parse().unwrap();
        let mut review = Review::default();
        let now = Instant::now();
        assert!(!review.lost(now, Some(first)));
        let other = TransportAddr::Ip("192.168.10.5:40001".parse().unwrap());
        let wifi = TransportAddr::Ip("192.168.10.6:40002".parse().unwrap());
        for snapshot in [
            [(true, false, &other), (false, false, &wifi)],
            [(false, false, &other), (true, false, &wifi)],
        ] {
            assert!(!review.lost(now, selected(snapshot.into_iter()).ok()));
            assert!(review.deadline.is_none());
        }
    }

    #[test]
    fn review_survives_a_brief_selection_gap() {
        let first = "192.168.10.5:40000".parse().unwrap();
        let mut now = Instant::now();
        let mut review = Review::default();
        for _ in 0..3 {
            assert!(!review.lost(now, None));
            now += Duration::from_millis(100);
            assert!(!review.lost(now, Some(first)));
        }
        assert!(review.lost(now, None));
        let mut review = Review::default();
        assert!(!review.lost(now, None));
        assert!(!review.lost(now + GRACE / 2, None));
        assert!(review.lost(now + GRACE, None));
    }

    fn fixture() -> VerifiedPath {
        VerifiedPath {
            connection: 1,
            path: Default::default(),
            peer: "192.168.10.5:40000".parse().unwrap(),
            local: "192.168.10.4".parse().unwrap(),
            index: 7,
        }
    }

    #[test]
    fn nearby_final_empty_snapshot_and_neighbor_refresh_preserve_a_reply() {
        let path = fixture();
        let mut review = Review::client(path);
        review.observe(None, None, true);
        assert_eq!(*review.reply_path(), ReplyPath::Empty);
        review.observe(None, Some(path), false);
        assert_eq!(*review.reply_path(), ReplyPath::NeighborPending);
        for other in [None, Some(VerifiedPath { index: 8, ..path })] {
            review.observe(None, other, false);
            review.observe(None, None, true);
            assert_eq!(*review.reply_path(), ReplyPath::Changed);
            review.observe(Some(path), None, false);
            assert_eq!(*review.reply_path(), ReplyPath::Verified);
        }
    }

    #[test]
    fn nearby_final_host_retries_only_an_empty_selection_on_the_original_path() {
        let samples = |second| {
            let mut values = [Ok(None), second, Ok(Some(1))].into_iter();
            retry_empty(Some(1), || values.next().unwrap())
        };
        assert_eq!(samples(Ok(Some(1))), Some(1));
        assert_eq!(samples(Ok(Some(2))), None);
        assert_eq!(samples(Err(())), None);
        assert_eq!(retry_empty(Some(1), || Ok(None)), None);
        assert_eq!(retry_empty(None::<u8>, || Ok(None)), None);
    }

    #[test]
    fn approval_is_bound_to_one_connection_path_and_interface() {
        let path = fixture();
        assert_ne!(
            path,
            VerifiedPath {
                connection: 2,
                ..path
            }
        );
        assert_ne!(
            path,
            VerifiedPath {
                path: iroh::endpoint::PathId::MAX,
                ..path
            }
        );
        assert_ne!(path, VerifiedPath { index: 8, ..path });
        assert_ne!(
            path,
            VerifiedPath {
                peer: "192.168.10.5:40001".parse().unwrap(),
                ..path
            }
        );
    }

    #[test]
    fn only_the_open_selected_ip_can_bind_a_review() {
        let first = "192.168.10.5:40000".parse().unwrap();
        let second = "192.168.10.5:40001".parse().unwrap();
        let ip = TransportAddr::Ip(first);
        let other = TransportAddr::Ip(second);
        let relay = TransportAddr::Relay("https://relay.example.org".parse().unwrap());
        let candidate = (false, false, &ip);
        assert_eq!(selected([candidate].into_iter()), Err(ROUTE_PENDING));
        assert_eq!(
            selected([(true, true, &ip)].into_iter()),
            Err(ROUTE_PENDING)
        );
        assert_eq!(
            selected([candidate, (true, false, &relay)].into_iter()),
            Err(ROUTE_INVALID)
        );
        assert_eq!(selected([(true, false, &ip)].into_iter()), Ok(first));
        assert_eq!(
            selected([candidate, (true, false, &other)].into_iter()),
            Ok(second)
        );
    }

    async fn endpoints() -> (crate::Endpoint, crate::Endpoint) {
        use crate::{Endpoint, RelayMode};
        use iroh::endpoint::presets;
        let local = || {
            Endpoint::builder(presets::Minimal)
                .relay_mode(RelayMode::Disabled)
                .clear_ip_transports()
                .bind_addr((std::net::Ipv4Addr::LOCALHOST, 0))
                .unwrap()
        };
        let server = local().alpns(vec![ALPN.to_vec()]).bind().await.unwrap();
        let client = local().bind().await.unwrap();
        (server, client)
    }

    #[tokio::test]
    async fn nearby_final_close_after_three_recovered_gaps_is_not_a_fourth_gap() {
        use deskpane_protocol::{
            read_message, write_message, MessageBody, PairResponse, WireMessage,
        };
        use std::future::Future;
        let (host, client) = endpoints().await;
        let addr = crate::EndpointAddr::new(host.id()).with_ip_addr(host.bound_sockets()[0]);
        let (conn, peer) = tokio::join!(client.connect(addr, ALPN), async {
            host.accept().await.unwrap().await.unwrap()
        });
        let conn = conn.unwrap();
        let (mut request, mut response) = conn.open_bi().await.unwrap();
        let tag = send(&mut request, &conn, "Visitor").await.unwrap();
        let (mut writer, mut reader) = peer.accept_bi().await.unwrap();
        assert_eq!(receive(&mut reader, &peer).await.unwrap().1, tag);

        // Simulate a verified LAN on loopback until the real connection closes.
        let path = fixture();
        let mut reviews: Vec<_> = (0..100)
            .map(|_| {
                let mut review = Review::client(path);
                for _ in 0..3 {
                    assert!(!review.lost(Instant::now(), None));
                    assert!(!review.lost(Instant::now(), Some(path.peer())));
                }
                review
            })
            .collect();
        let mut watches: Vec<_> = reviews
            .iter_mut()
            .map(|r| Box::pin(r.watch_with(&conn, |c| c.close_reason().is_none().then_some(path))))
            .collect();
        for watch in &mut watches {
            let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
            assert!(watch.as_mut().poll(&mut cx).is_pending());
        }
        let reply = WireMessage::v1(MessageBody::PairResponse(PairResponse {
            approved: true,
            host_id: "host".into(),
            host_name: "Host".into(),
            auth_token: Some("fixture".into()),
            reason: None,
            physical_interfaces: None,
        }));
        write_message(&mut writer, &reply).await.unwrap();
        writer.finish().unwrap();
        writer.stopped().await.unwrap();
        peer.close(0u32.into(), b"");
        conn.closed().await;
        // Make both arms ready without depending on packet timing.
        tokio::time::sleep(Duration::from_millis(510)).await;
        let mut lost = 0;
        for watch in watches {
            lost += usize::from(watch.await == ReviewEnd::Lost);
        }
        let msg = read_message(&mut response).await.unwrap().unwrap();
        assert!(matches!(msg.body, MessageBody::PairResponse(r) if r.approved));
        assert_eq!(lost, 0);
    }

    #[tokio::test]
    async fn review_ends_on_close_and_proofs_cannot_be_replayed() {
        use crate::EndpointAddr;
        use tokio::time::timeout;
        let (server, client) = endpoints().await;
        let socket = server.bound_sockets()[0];
        let remote = EndpointAddr::new(server.id()).with_ip_addr(socket);
        let mut previous = Vec::new();
        for _ in 0..2 {
            let (outgoing, incoming) = tokio::join!(client.connect(remote.clone(), ALPN), async {
                server.accept().await.unwrap().await.unwrap()
            });
            let outgoing = outgoing.unwrap();
            assert_eq!(wait_direct(&outgoing).await, Ok(socket));
            assert_eq!(verified(&outgoing), None);
            assert!(timeout(Duration::from_millis(30), path_lost(&outgoing))
                .await
                .is_err());
            if !previous.is_empty() {
                assert!(receive(&mut previous.as_slice(), &incoming).await.is_none());
            }
            previous.clear();
            let tag = send(&mut previous, &outgoing, "fixture").await.unwrap();
            let (_, check) = receive(&mut previous.as_slice(), &incoming).await.unwrap();
            assert!(tag == check);
            wait_direct(&incoming).await.unwrap();
            outgoing.close(0u32.into(), b"");
            timeout(Duration::from_secs(2), path_lost(&incoming))
                .await
                .unwrap();
        }
    }

    #[test]
    fn non_lan_routes_are_never_candidates() {
        for ip in [
            "127.0.0.1",
            "::1",
            "198.18.0.1",
            "100.99.1.1",
            "8.8.8.8",
            "169.254.1.1",
            "::",
        ] {
            let peer = SocketAddr::new(ip.parse().unwrap(), 42);
            assert!(!candidate(peer));
            assert!(
                interfaces::source(peer, &[("192.168.10.4/24".parse().unwrap(), 7)], false)
                    .is_none()
            )
        }
    }
}
