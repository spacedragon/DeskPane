//! A direct path alone does not establish LAN membership. Ask the OS which
//! source it would route to this peer (UDP connect sends no packet), then
//! require an on-link address on that same physical adapter.
use crate::{approval::direct, Connection};
use std::net::{IpAddr, SocketAddr};

fn on_link(local: IpAddr, peer: IpAddr, prefix: u8) -> bool {
    if local == peer {
        return false;
    }
    match (local, peer) {
        (IpAddr::V4(a), IpAddr::V4(b)) if (16..=30).contains(&prefix) => {
            let host = u32::MAX >> prefix;
            let b = u32::from(b);
            a.is_private()
                && ((u32::from(a) ^ b) & !host) == 0
                && b & host != 0
                && b & host != host
                && std::net::Ipv4Addr::from(b).is_private()
        }
        (IpAddr::V6(a), IpAddr::V6(b)) if (64..=126).contains(&prefix) => {
            let [first, second, ..] = a.segments();
            let global = (0x2000..=0x3fff).contains(&first)
                && first != 0x2002 // 6to4
                && !(first == 0x2001 && (second == 0 || second == 0xdb8))
                && !(first == 0x3fff && second < 0x1000);
            (a.is_unique_local() || a.is_unicast_link_local() || global)
                && (u128::from(a) ^ u128::from(b)) >> (128 - prefix) == 0
        }
        _ => false,
    }
}

fn physical_name(name: &str) -> bool {
    let s = name.to_ascii_lowercase();
    ![
        "virtual",
        "vethernet",
        "vpn",
        "tunnel",
        "utun",
        "tap-",
        "wireguard",
        "tailscale",
        "zerotier",
        "wintun",
        "hyper-v",
        "vmware",
        "hamachi",
        "loopback",
        "bridge",
        "overlay",
    ]
    .iter()
    .any(|n| s.contains(n))
}

fn route(peer: SocketAddr, require_neighbor: bool) -> Option<()> {
    let peer = match peer.ip().to_canonical() {
        IpAddr::V4(ip) => SocketAddr::new(ip.into(), peer.port()),
        IpAddr::V6(ip)
            if ip.is_unicast_link_local()
                && matches!(peer, SocketAddr::V6(a) if a.scope_id()==0) =>
        {
            return None
        }
        _ => peer,
    };
    platform_route(peer, require_neighbor)
}

#[cfg(not(windows))]
fn platform_route(peer: SocketAddr, require_neighbor: bool) -> Option<()> {
    use netdev::interface::types::InterfaceType::*;
    use std::net::UdpSocket;
    let socket = UdpSocket::bind(if peer.is_ipv4() {
        "0.0.0.0:0"
    } else {
        "[::]:0"
    })
    .ok()?;
    socket.connect(peer).ok()?;
    let local = socket.local_addr().ok()?.ip();
    netdev::get_interfaces()
        .into_iter()
        .find(|i| {
            i.is_up()
                && !i.is_point_to_point()
                && !i.is_loopback()
                && !i.is_tun()
                && i.is_physical()
                && matches!(i.if_type, Ethernet | Wireless80211 | GigabitEthernet)
                && physical_name(&format!(
                    "{} {} {}",
                    i.name,
                    i.description.as_deref().unwrap_or_default(),
                    i.friendly_name.as_deref().unwrap_or_default()
                ))
                && match local {
                    IpAddr::V4(v) => i
                        .ipv4
                        .iter()
                        .any(|a| a.addr() == v && on_link(local, peer.ip(), a.prefix_len())),
                    IpAddr::V6(v) => {
                        matches!(peer,SocketAddr::V6(a) if a.scope_id()==0 || a.scope_id()==i.index)
                            // A temporary source may itself be a /128.
                            && i.ipv6.iter().any(|a| a.addr() == v)
                            && i.ipv6.iter().any(|a| a.contains(&v) && on_link(local, peer.ip(), a.prefix_len()))
                    }
                }
        })
        .filter(|i| physical_route(peer, i.index, &i.name, require_neighbor))
        .map(|_| ())
}

/// The same peer without its off-link IP addresses, or nothing if that would not
/// narrow the choice. Only a dial hint. Negotiation requires a fresh lookup with a
/// resolved neighbor for the actual selected QUIC path at both ends.
pub async fn preferred(addr: crate::EndpointAddr) -> Option<crate::EndpointAddr> {
    tokio::task::spawn_blocking(move || narrow(addr, |sa| route(sa, false).is_some()))
        .await
        .ok()
        .flatten()
}

fn narrow(
    mut addr: crate::EndpointAddr,
    on_link: impl Fn(SocketAddr) -> bool,
) -> Option<crate::EndpointAddr> {
    let all = addr.ip_addrs().count();
    let mut probes = 0;
    addr.addrs.retain(|a| match a {
        crate::iroh::TransportAddr::Ip(sa) => {
            probes += 1;
            probes <= 12 && on_link(*sa)
        }
        // A connection only fails over to relays known when it was opened.
        _ => true,
    });
    (1..all).contains(&addr.ip_addrs().count()).then_some(addr)
}

#[cfg(any(windows, target_os = "linux", test))]
pub(crate) fn unicast(mac: &[u8]) -> bool {
    mac.len() == 6 && mac[0] & 1 == 0 && mac.iter().any(|v| *v != 0)
}

#[cfg(windows)]
fn platform_route(peer: SocketAddr, require_neighbor: bool) -> Option<()> {
    physical_neighbor(peer, require_neighbor, None).then_some(())
}

// Avoid enumerating unrelated adapters or resolving gateway ARP on every
// heartbeat. GetBestRoute2 supplies both source address and on-link prefix.
#[cfg(windows)]
pub(crate) fn physical_neighbor(
    peer: SocketAddr,
    require_neighbor: bool,
    expected: Option<(IpAddr, u32)>,
) -> bool {
    use std::{mem::zeroed, ptr::null};
    use windows_sys::Win32::NetworkManagement::Ndis::{
        IfOperStatusUp, MediaConnectStateConnected, TUNNEL_TYPE_NONE,
    };
    use windows_sys::Win32::{NetworkManagement::IpHelper::*, Networking::WinSock::*};
    // All rows start zeroed as required by IP Helper. Only access the union
    // member matching the address family. No cache writes or active probes.
    unsafe {
        let mut dst: SOCKADDR_INET = zeroed();
        match peer {
            SocketAddr::V4(v) => {
                dst.Ipv4.sin_family = AF_INET;
                dst.Ipv4.sin_addr.S_un.S_addr = u32::from_ne_bytes(v.ip().octets());
            }
            SocketAddr::V6(v) => {
                dst.Ipv6.sin6_family = AF_INET6;
                dst.Ipv6.sin6_addr.u.Byte = v.ip().octets();
                dst.Ipv6.Anonymous.sin6_scope_id = v.scope_id();
            }
        }
        let mut route: MIB_IPFORWARD_ROW2 = zeroed();
        let mut src: SOCKADDR_INET = zeroed();
        if GetBestRoute2(null(), 0, null(), &dst, 0, &mut route, &mut src) != 0
            || route.Loopback != 0
            || route.NextHop.si_family != dst.si_family
            || src.si_family != dst.si_family
        {
            return false;
        }
        let index = route.InterfaceIndex;
        let local = match peer {
            SocketAddr::V4(_) => {
                if route.NextHop.Ipv4.sin_addr.S_un.S_addr != 0 {
                    return false;
                }
                IpAddr::from(src.Ipv4.sin_addr.S_un.S_addr.to_ne_bytes())
            }
            SocketAddr::V6(sa) => {
                if route.NextHop.Ipv6.sin6_addr.u.Byte != [0; 16]
                    || (sa.scope_id() != 0 && sa.scope_id() != index)
                {
                    return false;
                }
                IpAddr::from(src.Ipv6.sin6_addr.u.Byte)
            }
        };
        if expected.is_some_and(|e| e != (local, index))
            || !on_link(local, peer.ip(), route.DestinationPrefix.PrefixLength)
        {
            return false;
        }
        let mut adapter: MIB_IF_ROW2 = zeroed();
        adapter.InterfaceIndex = index;
        // HardwareInterface is bit 0 of InterfaceAndOperStatusFlags.
        if GetIfEntry2(&mut adapter) != 0
            || adapter.InterfaceAndOperStatusFlags._bitfield & 1 == 0
            || adapter.OperStatus != IfOperStatusUp
            || adapter.MediaConnectState != MediaConnectStateConnected
            || adapter.TunnelType != TUNNEL_TYPE_NONE
            || !matches!(
                adapter.Type,
                IF_TYPE_ETHERNET_CSMACD | IF_TYPE_IEEE80211 | IF_TYPE_GIGABITETHERNET
            )
            || (expected.is_none()
                && (!physical_name(&String::from_utf16_lossy(&adapter.Alias))
                    || !physical_name(&String::from_utf16_lossy(&adapter.Description))))
        {
            return false;
        }
        if !require_neighbor {
            return true;
        }
        let mut row: MIB_IPNET_ROW2 = zeroed();
        row.Address = dst;
        row.InterfaceIndex = index;
        GetIpNetEntry2(&mut row) == 0
            && row.PhysicalAddressLength == 6
            && (NlnsProbe..=NlnsPermanent).contains(&row.State)
            && unicast(&row.PhysicalAddress[..6])
    }
}

#[cfg(target_os = "macos")]
pub(crate) mod darwin;
#[cfg(target_os = "macos")]
fn physical_route(peer: SocketAddr, index: u32, name: &str, neighbor: bool) -> bool {
    name.strip_prefix("en")
        .is_some_and(|n| n.parse::<u32>().is_ok())
        && darwin::physical_route(peer, index, neighbor)
}

#[cfg(not(any(windows, target_os = "macos")))]
fn physical_route(_: SocketAddr, _: u32, _: &str, _: bool) -> bool {
    false
}

fn fits(mtu: Option<usize>) -> bool {
    mtu.is_some_and(|n| n >= deskpane_protocol::MEDIA_HEADER_LEN + 960)
}

pub fn candidate(c: &Connection) -> Option<SocketAddr> {
    if !fits(c.max_datagram_size()) {
        return None;
    }
    direct(c)
}

pub async fn verified(c: &Connection) -> Option<SocketAddr> {
    let addr = candidate(c)?;
    tokio::task::spawn_blocking(move || route(addr, true))
        .await
        .ok()??;
    candidate(c).filter(|v| *v == addr)
}

/// Revalidate even when the peer address stays the same (e.g. VPN routes).
/// A slow OS lookup must not block media delivery or renew an old verdict.
pub fn monitor(conn: Connection) -> tokio::sync::watch::Receiver<Option<SocketAddr>> {
    use tokio::time::{sleep, timeout, Duration};
    let (tx, rx) = tokio::sync::watch::channel(None);
    tokio::spawn(async move {
        loop {
            let verdict = timeout(Duration::from_millis(500), verified(&conn))
                .await
                .unwrap_or_default();
            if tx.send(verdict).is_err() {
                return;
            }
            tokio::select! {
                _=tx.closed()=>return,
                _=sleep(Duration::from_millis(500))=>{}
            }
        }
    });
    rx
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn head_start_drops_only_off_link_addresses() {
        let lan: SocketAddr = "192.168.2.2:7".parse().unwrap();
        let vpn: SocketAddr = "100.64.0.2:7".parse().unwrap();
        let relay: crate::RelayUrl = "https://relay.example".parse().unwrap();
        let addr = crate::EndpointAddr::new(crate::SecretKey::generate().public())
            .with_relay_url(relay)
            .with_ip_addr(lan);
        // Nothing to prefer, so the ordinary dial handles it.
        assert!(narrow(addr.clone(), |_| true).is_none());
        let addr = addr.with_ip_addr(vpn);
        assert!(narrow(addr.clone(), |_| false).is_none());
        let hint = narrow(addr, |sa| sa == lan).unwrap();
        assert_eq!(hint.ip_addrs().collect::<Vec<_>>(), [&lan]);
        assert_eq!(hint.relay_urls().count(), 1);
    }
    #[test]
    fn rejects_invalid_link_addresses() {
        assert!(!unicast(&[0; 6]) && !unicast(&[255; 6]) && unicast(&[2; 6]));
    }
    #[test]
    fn conservative_routes() {
        assert!(!fits(None) && !fits(Some(975)) && fits(Some(976)));
        for (a, b, p, ok) in [
            ("192.168.2.1", "192.168.2.2", 24, true),
            ("10.1.2.4", "10.2.3.4", 8, false),
            ("10.1.2.4", "10.1.2.255", 24, false),
            ("10.1.2.4", "10.1.3.1", 24, false),
            ("8.8.8.8", "8.8.8.9", 24, false),
            ("100.64.0.1", "100.64.0.2", 24, false),
            ("fd11::2", "fd11::3", 64, true),
            ("fe80::1", "fe80::3", 64, true),
            ("2001:4860::1", "2001:4860::2", 64, true),
            ("2001:4860::1", "2001:4860:0:1::2", 64, false),
            ("2001:db8::1", "2001:db8::2", 64, false),
            ("2002::1", "2002::2", 64, false),
            ("fd11::1", "fd11:1::1", 64, false),
            ("::1", "::1", 128, false),
        ] {
            assert_eq!(on_link(a.parse().unwrap(), b.parse().unwrap(), p), ok);
        }
        for n in [
            "TAP-Windows",
            "vEthernet",
            "utun0",
            "Virtual NIC",
            "WireGuard",
        ] {
            assert!(!physical_name(n));
        }
    }
}
