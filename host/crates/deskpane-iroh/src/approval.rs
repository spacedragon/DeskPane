use deskpane_i18n as tr;
use n0_future::StreamExt;
// Opt-in ALPN, no fallback to the code protocol. The comparison words and
// proof are disjoint parts of a TLS exporter on this authenticated connection.
use crate::{iroh::TransportAddr, Connection};
use std::net::{IpAddr, SocketAddr};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
pub const ALPN: &[u8] = b"deskpane/lan-approval/1";

pub fn nearby(ip: IpAddr) -> bool {
    use netdev::interface::types::InterfaceType;
    let IpAddr::V4(ip) = ip.to_canonical() else {
        return false;
    };
    if !ip.is_private() {
        return false;
    }
    netdev::get_interfaces().iter().any(|i| {
        i.is_up()
            && !i.is_point_to_point()
            && !i.is_loopback()
            && matches!(
                i.if_type,
                InterfaceType::Ethernet
                    | InterfaceType::Wireless80211
                    | InterfaceType::GigabitEthernet
            )
            && i.ipv4.iter().any(|a| {
                a.addr() != ip
                    && a.addr().is_private()
                    && a.prefix_len() >= 16
                    && a.contains(&ip)
                    && a.broadcast() != ip
                    && a.network() != ip
            })
    })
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

/// A review is bound to one selected socket, including its port.
pub async fn path_lost(c: &Connection, addr: SocketAddr) {
    let mut paths = c.paths_stream();
    while let Some(snapshot) = paths.next().await {
        if selection(&snapshot) != Ok(addr) {
            break;
        }
    }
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
    w.write_all(&frame).await.map_err(|_| tr::request_failed())?;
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

    #[tokio::test]
    async fn direct_watcher_binds_the_socket_and_proofs_cannot_be_replayed() {
        use crate::{Endpoint, EndpointAddr, RelayMode};
        use iroh::endpoint::presets;
        use std::time::Duration;
        use tokio::time::timeout;
        let local = || {
            Endpoint::builder(presets::Minimal)
                .relay_mode(RelayMode::Disabled)
                .clear_ip_transports()
                .bind_addr((std::net::Ipv4Addr::LOCALHOST, 0))
                .unwrap()
        };
        let server = local().alpns(vec![ALPN.to_vec()]).bind().await.unwrap();
        let client = local().bind().await.unwrap();
        let socket = server.bound_sockets()[0];
        let remote = EndpointAddr::new(server.id()).with_ip_addr(socket);
        let mut previous = Vec::new();
        for _ in 0..2 {
            let (outgoing, incoming) = tokio::join!(client.connect(remote.clone(), ALPN), async {
                server.accept().await.unwrap().await.unwrap()
            });
            let outgoing = outgoing.unwrap();
            assert_eq!(wait_direct(&outgoing).await, Ok(socket));
            assert!(!nearby(socket.ip()));
            let mut changed = socket;
            changed.set_port(socket.port() ^ 1);
            timeout(Duration::from_secs(1), path_lost(&outgoing, changed))
                .await
                .unwrap();
            assert!(
                timeout(Duration::from_millis(30), path_lost(&outgoing, socket))
                    .await
                    .is_err()
            );
            if !previous.is_empty() {
                assert!(receive(&mut previous.as_slice(), &incoming).await.is_none());
            }
            previous.clear();
            let tag = send(&mut previous, &outgoing, "fixture").await.unwrap();
            let (_, check) = receive(&mut previous.as_slice(), &incoming).await.unwrap();
            assert!(tag == check);
            let peer = wait_direct(&incoming).await.unwrap();
            outgoing.close(0u32.into(), b"");
            timeout(Duration::from_secs(2), path_lost(&incoming, peer))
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
            assert!(!super::nearby(ip.parse().unwrap()))
        }
    }
}
