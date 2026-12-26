//! Discovery, display and approval have different reachability requirements.
#[cfg(target_os = "linux")]
mod linux;
use netdev::{interface::types::InterfaceType, ipnet::Ipv4Net, Interface};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};

#[cfg(windows)]
fn hardware(i: &Interface) -> bool {
    use windows_sys::Win32::NetworkManagement::{
        IpHelper::{GetIfEntry2, MIB_IF_ROW2},
        Ndis::{IfOperStatusUp, MediaConnectStateConnected, TUNNEL_TYPE_NONE},
    };
    // The low bit of InterfaceAndOperStatusFlags is HardwareInterface.
    unsafe {
        let mut row: MIB_IF_ROW2 = std::mem::zeroed();
        row.InterfaceIndex = i.index;
        GetIfEntry2(&mut row) == 0
            && row.InterfaceAndOperStatusFlags._bitfield & 1 != 0
            && row.OperStatus == IfOperStatusUp
            && row.MediaConnectState == MediaConnectStateConnected
            && row.TunnelType == TUNNEL_TYPE_NONE
    }
}

#[cfg(target_os = "linux")]
fn hardware(i: &Interface) -> bool {
    // A virtual Ethernet pair can be up, running and have a MAC address.
    std::path::Path::new("/sys/class/net")
        .join(&i.name)
        .join("device")
        .exists()
}

#[cfg(not(any(target_os = "linux", windows)))]
fn hardware(i: &Interface) -> bool {
    i.is_physical()
}

fn eligible(kind: InterfaceType, physical: bool) -> bool {
    use InterfaceType::*;
    physical && matches!(kind, Ethernet | Wireless80211 | GigabitEthernet)
}

pub(crate) fn tunnel(i: &Interface) -> bool {
    i.is_tun() || matches!(i.if_type, InterfaceType::Tunnel | InterfaceType::Ppp)
}

fn physical(i: &Interface) -> bool {
    i.is_up()
        && i.is_running()
        && !i.is_loopback()
        && !i.is_point_to_point()
        && !tunnel(i)
        && eligible(i.if_type, hardware(i))
}

pub(crate) type Network = (Ipv4Net, u32);

pub(crate) fn networks() -> impl Iterator<Item = Network> {
    netdev::get_interfaces()
        .into_iter()
        .filter(physical)
        .flat_map(|i| {
            i.ipv4
                .into_iter()
                .filter(|n| n.addr().is_private())
                .map(move |n| (n, i.index))
        })
}

fn choose(listen: SocketAddr, addresses: impl Iterator<Item = IpAddr>) -> Option<SocketAddr> {
    if !listen.ip().is_unspecified() {
        return crate::lan::usable(listen.ip()).then_some(listen);
    }
    addresses
        .filter(|ip| crate::lan::usable(*ip) && ip.is_ipv4() == listen.is_ipv4())
        .filter(|ip| !matches!(ip, IpAddr::V4(v) if matches!(v.octets(),[100,64..=127,_,_])))
        .filter(|ip| !matches!(ip, IpAddr::V6(v) if v.is_unicast_link_local()))
        .min_by_key(|ip| match ip {
            IpAddr::V4(v) if v.is_private() => (0, *ip),
            IpAddr::V4(v) if v.is_link_local() => (2, *ip),
            _ => (1, *ip),
        })
        .map(|ip| SocketAddr::new(ip, listen.port()))
}

pub fn lan_address(listen: SocketAddr) -> Option<String> {
    let adapters = netdev::get_interfaces();
    if adapters
        .iter()
        .any(|i| tunnel(i) && i.ip_addrs().contains(&listen.ip()))
    {
        return None;
    }
    choose(
        listen,
        adapters
            .iter()
            .filter(|i| physical(i))
            .flat_map(|i| i.ip_addrs()),
    )
    .map(|a| a.to_string())
}

fn on_link(net: Ipv4Net, peer: Ipv4Addr) -> bool {
    net.prefix_len() >= 16
        && net.addr() != net.network()
        && net.addr() != net.broadcast()
        && peer.is_private()
        && net.contains(&peer)
        && peer != net.addr()
        && peer != net.broadcast()
        && peer != net.network()
}

/// UDP connect asks the OS for the route to this peer without sending data.
pub(crate) fn source(peer: SocketAddr, nets: &[Network], neighbor: bool) -> Option<Network> {
    source_with(peer, nets, |ip| {
        let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).ok()?;
        socket.connect((ip, peer.port())).ok()?;
        Some(socket.local_addr().ok()?.ip())
    })
    .filter(|(net, index)| {
        let peer = SocketAddr::new(peer.ip().to_canonical(), peer.port());
        #[cfg(windows)]
        {
            crate::pcm::physical_neighbor(peer, neighbor, Some((net.addr().into(), *index)))
        }
        #[cfg(target_os = "macos")]
        {
            let _ = net;
            crate::pcm::darwin::physical_route(peer, *index, neighbor)
        }
        #[cfg(target_os = "linux")]
        {
            let IpAddr::V4(ip) = peer.ip() else {
                return false;
            };
            linux::check(ip, net.addr(), *index, neighbor)
        }
        #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
        {
            let _ = (peer, net, index, neighbor);
            false
        }
    })
}

fn source_with(
    peer: SocketAddr,
    nets: &[Network],
    route: impl FnOnce(Ipv4Addr) -> Option<IpAddr>,
) -> Option<Network> {
    let IpAddr::V4(ip) = peer.ip().to_canonical() else {
        return None;
    };
    if !nets.iter().any(|(n, _)| on_link(*n, ip)) {
        return None;
    }
    let local = route(ip)?;
    nets.iter()
        .copied()
        .find(|(n, _)| local == IpAddr::V4(n.addr()) && on_link(*n, ip))
}

#[cfg(test)]
mod tests {
    use super::*;
    use InterfaceType::*;

    #[test]
    fn matching_a_physical_subnet_is_not_enough_when_the_route_uses_a_tunnel() {
        let nets = [
            ("192.168.10.4/24".parse().unwrap(), 7),
            ("10.1.1.4/24".parse().unwrap(), 8),
        ];
        let peer = "192.168.10.5:1234".parse().unwrap();
        for (local, valid) in [
            ("192.168.10.4", true),
            ("10.1.1.4", false),
            ("198.18.1.2", false),
            ("100.64.1.2", false),
        ] {
            assert_eq!(
                source_with(peer, &nets, |_| local.parse().ok()).is_some(),
                valid
            );
        }
        for peer in [
            "192.168.10.0:42",
            "192.168.10.255:42",
            "192.168.10.4:42",
            "10.0.0.1:42",
            "100.64.1.2:42",
            "198.18.1.2:42",
        ] {
            assert!(source_with(peer.parse().unwrap(), &nets, |_| panic!()).is_none());
        }
    }

    #[test]
    fn skip_virtual_and_unusable_addresses_even_when_first() {
        assert!(!eligible(Tunnel, true));
        assert!(!eligible(Ethernet, false));
        assert!(eligible(Wireless80211, true));
        let listen = "0.0.0.0:42".parse().unwrap();
        let addresses = [
            "198.19.1.1",
            "100.64.0.1",
            "127.0.0.1",
            "169.254.1.1",
            "192.0.2.5",
            "192.168.10.4",
        ];
        for (limit, expected) in [(3, None), (4, Some(3)), (5, Some(4)), (6, Some(5))] {
            assert_eq!(
                choose(
                    listen,
                    addresses[..limit].iter().map(|v| v.parse().unwrap())
                )
                .map(|a| a.ip()),
                expected.map(|idx: usize| addresses[idx].parse().unwrap())
            );
        }
        let explicit = "[2001:db8::1]:42".parse().unwrap();
        assert_eq!(choose(explicit, std::iter::empty()), Some(explicit));
    }
}
