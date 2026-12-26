//! LAN hints and approval share the same adapter policy. A default route
//! alone may point into a tunnel, even when Ethernet is connected.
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

pub(crate) fn adapters() -> impl Iterator<Item = Interface> {
    netdev::get_interfaces().into_iter().filter(|i| {
        i.is_up()
            && i.is_running()
            && !i.is_loopback()
            && !i.is_point_to_point()
            && !i.is_tun()
            && eligible(i.if_type, hardware(i))
    })
}

pub(crate) fn private(net: &Ipv4Net) -> bool {
    net.addr().is_private() && net.network() != net.addr() && net.broadcast() != net.addr()
}

pub(crate) fn networks() -> impl Iterator<Item = Ipv4Net> {
    adapters().flat_map(|i| i.ipv4).filter(private)
}

fn choose(listen: SocketAddr, networks: impl Iterator<Item = Ipv4Net>) -> Option<SocketAddr> {
    networks
        .filter(private)
        .filter(|n| {
            listen.ip().is_unspecified() || listen.ip().to_canonical() == IpAddr::V4(n.addr())
        })
        .map(|n| SocketAddr::new(n.addr().into(), listen.port()))
        .min()
}

pub fn lan_address(listen: SocketAddr) -> Option<String> {
    choose(listen, adapters().flat_map(|i| i.ipv4)).map(|a| a.to_string())
}

fn on_link(net: Ipv4Net, peer: Ipv4Addr) -> bool {
    net.prefix_len() >= 16
        && peer.is_private()
        && net.contains(&peer)
        && peer != net.addr()
        && peer != net.broadcast()
        && peer != net.network()
}

/// UDP connect asks the OS for the route to this peer without sending data.
pub(crate) fn source(peer: SocketAddr, nets: &[Ipv4Net]) -> Option<Ipv4Net> {
    source_with(peer, nets, |ip| {
        let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).ok()?;
        socket.connect((ip, peer.port())).ok()?;
        Some(socket.local_addr().ok()?.ip())
    })
}

fn source_with(
    peer: SocketAddr,
    nets: &[Ipv4Net],
    route: impl FnOnce(Ipv4Addr) -> Option<IpAddr>,
) -> Option<Ipv4Net> {
    let IpAddr::V4(ip) = peer.ip().to_canonical() else {
        return None;
    };
    if !nets.iter().any(|n| on_link(*n, ip)) {
        return None;
    }
    let local = route(ip)?;
    nets.iter()
        .copied()
        .find(|n| local == IpAddr::V4(n.addr()) && on_link(*n, ip))
}

#[cfg(test)]
mod tests {
    use super::*;
    use InterfaceType::*;

    #[test]
    fn matching_a_physical_subnet_is_not_enough_when_the_route_uses_a_tunnel() {
        let nets = [
            "192.168.10.4/24".parse().unwrap(),
            "10.1.1.4/24".parse().unwrap(),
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
        let interfaces = [
            (Tunnel, false, "10.0.0.1/24"),
            (Ethernet, false, "10.0.1.1/24"),
            (Ethernet, true, "198.19.1.1/24"),
            (Ethernet, true, "100.64.0.1/24"),
            (Ethernet, true, "127.0.0.1/8"),
            (Ethernet, true, "169.254.1.1/16"),
            (Wireless80211, true, "192.168.10.4/24"),
        ];
        let nets = interfaces
            .into_iter()
            .filter(|(kind, hardware, _)| eligible(*kind, *hardware))
            .map(|(_, _, net)| net.parse().unwrap());
        let listen = "0.0.0.0:42".parse().unwrap();
        assert_eq!(
            choose(listen, nets.clone()),
            Some("192.168.10.4:42".parse().unwrap())
        );
        assert_eq!(choose(listen, nets.clone().take(4)), None);
        assert_eq!(choose("10.0.1.1:42".parse().unwrap(), nets), None);
    }
}
