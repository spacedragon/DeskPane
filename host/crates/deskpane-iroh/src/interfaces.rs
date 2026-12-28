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
    physical_networks().map(|(net, index, _)| (net, index))
}

pub(crate) fn physical_networks() -> impl Iterator<Item = (Ipv4Net, u32, &'static str)> {
    netdev::get_interfaces()
        .into_iter()
        .filter(physical)
        .flat_map(|i| {
            i.ipv4
                .into_iter()
                .filter(|n| n.addr().is_private())
                .map(move |n| (n, i.index, if matches!(i.if_type, InterfaceType::Wireless80211) {
                    "wifi"
                } else { "ethernet" }))
        })
}

/// A physical interface address eligible for WebRTC ICE sockets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RtcNetwork {
    pub net: netdev::ipnet::IpNet,
    pub index: u32,
    pub kind: &'static str,
}

/// Read-only comparison between the system default UDP route, a
/// source-constrained route for the socket's bound local IP, and ephemeral
/// bound/unbound UDP `connect` routing on Windows. Contains no addresses,
/// interface names or host identifiers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UdpRouteCheck {
    pub sys_ok: bool,
    pub sys_if_kind: &'static str,
    pub sys_same_if: bool,
    pub sys_same_src: bool,
    pub sys_on_link: bool,
    pub src_ok: bool,
    pub src_if_kind: &'static str,
    pub src_same_if: bool,
    pub src_matches_sys_if: bool,
    pub unbound_connect_ok: bool,
    pub unbound_connect_same_src: bool,
    pub bound_connect_ok: bool,
    pub weak_host_send: Option<bool>,
    pub weak_host_recv: Option<bool>,
}

#[cfg(any(windows, test))]
#[derive(Clone, Copy, Debug)]
struct RouteSample {
    index: u32,
    src: IpAddr,
    if_kind: &'static str,
    on_link: bool,
}

#[cfg(any(windows, test))]
#[derive(Clone, Copy, Debug)]
struct RouteObservation {
    local: IpAddr,
    if_index: u32,
    sys: Option<RouteSample>,
    src: Option<RouteSample>,
    unbound_src: Option<IpAddr>,
    bound_ok: bool,
    weak_host_send: Option<bool>,
    weak_host_recv: Option<bool>,
}

#[cfg(any(windows, test))]
fn summarize_udp_route(obs: RouteObservation) -> UdpRouteCheck {
    let sys_same_if = obs.if_index != 0 && obs.sys.is_some_and(|r| r.index == obs.if_index);
    let src_same_if = obs.if_index != 0 && obs.src.is_some_and(|r| r.index == obs.if_index);
    let src_matches_sys_if = match (obs.sys, obs.src) {
        (Some(a), Some(b)) => a.index == b.index,
        _ => false,
    };
    UdpRouteCheck {
        sys_ok: obs.sys.is_some(),
        sys_if_kind: obs.sys.map_or("unknown", |r| r.if_kind),
        sys_same_if,
        sys_same_src: obs.sys.is_some_and(|r| r.src == obs.local),
        sys_on_link: obs.sys.is_some_and(|r| r.on_link),
        src_ok: obs.src.is_some(),
        src_if_kind: obs.src.map_or("unknown", |r| r.if_kind),
        src_same_if,
        src_matches_sys_if,
        unbound_connect_ok: obs.unbound_src.is_some(),
        unbound_connect_same_src: obs.unbound_src == Some(obs.local),
        bound_connect_ok: obs.bound_ok,
        weak_host_send: obs.weak_host_send,
        weak_host_recv: obs.weak_host_recv,
    }
}

#[cfg(windows)]
fn sockaddr_inet(addr: SocketAddr) -> windows_sys::Win32::Networking::WinSock::SOCKADDR_INET {
    use windows_sys::Win32::Networking::WinSock::{AF_INET, AF_INET6, SOCKADDR_INET};
    unsafe {
        let mut sa: SOCKADDR_INET = std::mem::zeroed();
        match addr {
            SocketAddr::V4(v) => {
                sa.Ipv4.sin_family = AF_INET;
                sa.Ipv4.sin_port = v.port().to_be();
                sa.Ipv4.sin_addr.S_un.S_addr = u32::from_ne_bytes(v.ip().octets());
            }
            SocketAddr::V6(v) => {
                sa.Ipv6.sin6_family = AF_INET6;
                sa.Ipv6.sin6_port = v.port().to_be();
                sa.Ipv6.sin6_addr.u.Byte = v.ip().octets();
                sa.Ipv6.Anonymous.sin6_scope_id = v.scope_id();
            }
        }
        sa
    }
}

#[cfg(windows)]
fn classify_if_kind(if_index: u32) -> &'static str {
    use windows_sys::Win32::NetworkManagement::{
        IpHelper::{
            GetIfEntry2, IF_TYPE_ETHERNET_CSMACD, IF_TYPE_GIGABITETHERNET, IF_TYPE_IEEE80211,
            IF_TYPE_PPP, IF_TYPE_SOFTWARE_LOOPBACK, IF_TYPE_TUNNEL, MIB_IF_ROW2,
        },
        Ndis::TUNNEL_TYPE_NONE,
    };
    unsafe {
        let mut row: MIB_IF_ROW2 = std::mem::zeroed();
        row.InterfaceIndex = if_index;
        if GetIfEntry2(&mut row) != 0 {
            return "unknown";
        }
        if row.Type == IF_TYPE_SOFTWARE_LOOPBACK {
            "loopback"
        } else if row.TunnelType != TUNNEL_TYPE_NONE
            || matches!(row.Type, IF_TYPE_TUNNEL | IF_TYPE_PPP)
        {
            "tunnel"
        } else if row.InterfaceAndOperStatusFlags._bitfield & 1 != 0
            && matches!(
                row.Type,
                IF_TYPE_ETHERNET_CSMACD | IF_TYPE_IEEE80211 | IF_TYPE_GIGABITETHERNET
            )
        {
            "physical"
        } else {
            "virtual"
        }
    }
}

#[cfg(windows)]
fn best_route(source: Option<IpAddr>, dest: SocketAddr) -> Option<RouteSample> {
    use std::{mem::zeroed, ptr::null};
    use windows_sys::Win32::{
        NetworkManagement::IpHelper::{GetBestRoute2, MIB_IPFORWARD_ROW2},
        Networking::WinSock::SOCKADDR_INET,
    };
    let dst = sockaddr_inet(dest);
    let src_sa = source.map(|ip| sockaddr_inet(SocketAddr::new(ip, 0)));
    unsafe {
        let mut route: MIB_IPFORWARD_ROW2 = zeroed();
        let mut best_src: SOCKADDR_INET = zeroed();
        let src_ptr = src_sa.as_ref().map_or(null(), std::ptr::from_ref);
        if GetBestRoute2(null(), 0, src_ptr, &dst, 0, &mut route, &mut best_src) != 0
            || best_src.si_family != dst.si_family
            || route.NextHop.si_family != dst.si_family
        {
            return None;
        }
        let (src, on_link) = match dest {
            SocketAddr::V4(_) => (
                IpAddr::from(best_src.Ipv4.sin_addr.S_un.S_addr.to_ne_bytes()),
                route.NextHop.Ipv4.sin_addr.S_un.S_addr == 0,
            ),
            SocketAddr::V6(_) => (
                IpAddr::from(best_src.Ipv6.sin6_addr.u.Byte),
                route.NextHop.Ipv6.sin6_addr.u.Byte == [0; 16],
            ),
        };
        Some(RouteSample {
            index: route.InterfaceIndex,
            src,
            if_kind: classify_if_kind(route.InterfaceIndex),
            on_link,
        })
    }
}

#[cfg(windows)]
fn weak_host_flags(if_index: u32, ipv4: bool) -> (Option<bool>, Option<bool>) {
    use windows_sys::Win32::{
        NetworkManagement::IpHelper::{
            GetIpInterfaceEntry, InitializeIpInterfaceEntry, MIB_IPINTERFACE_ROW,
        },
        Networking::WinSock::{AF_INET, AF_INET6},
    };
    if if_index == 0 {
        return (None, None);
    }
    unsafe {
        let mut row: MIB_IPINTERFACE_ROW = std::mem::zeroed();
        InitializeIpInterfaceEntry(&mut row);
        row.Family = if ipv4 { AF_INET } else { AF_INET6 };
        row.InterfaceIndex = if_index;
        if GetIpInterfaceEntry(&mut row) != 0 {
            return (None, None);
        }
        (Some(row.WeakHostSend != 0), Some(row.WeakHostReceive != 0))
    }
}

#[cfg(windows)]
pub(crate) fn inspect_udp_route(
    local: IpAddr,
    if_index: u32,
    dest: SocketAddr,
) -> Option<UdpRouteCheck> {
    if local.is_ipv4() != dest.is_ipv4() {
        return None;
    }
    let sys = best_route(None, dest);
    let src = best_route(Some(local), dest);
    let unbound_src = UdpSocket::bind(if dest.is_ipv4() {
        "0.0.0.0:0"
    } else {
        "[::]:0"
    })
    .ok()
    .and_then(|s| {
        s.connect(dest).ok()?;
        Some(s.local_addr().ok()?.ip())
    });
    let bound_ok = UdpSocket::bind((local, 0))
        .ok()
        .is_some_and(|s| s.connect(dest).is_ok());
    let (weak_host_send, weak_host_recv) = weak_host_flags(if_index, local.is_ipv4());
    Some(summarize_udp_route(RouteObservation {
        local,
        if_index,
        sys,
        src,
        unbound_src,
        bound_ok,
        weak_host_send,
        weak_host_recv,
    }))
}

#[cfg(not(windows))]
pub(crate) fn inspect_udp_route(
    _local: IpAddr,
    _if_index: u32,
    _dest: SocketAddr,
) -> Option<UdpRouteCheck> {
    None
}

pub(crate) fn rtc_networks(full: bool) -> Vec<RtcNetwork> {
    let mut nets = Vec::new();
    for i in netdev::get_interfaces().into_iter().filter(physical) {
        let kind = if matches!(i.if_type, InterfaceType::Wireless80211) {
            "wifi"
        } else {
            "ethernet"
        };
        let index = i.index;
        for net in i.ipv4 {
            if net.addr().is_private()
                || (full && !net.addr().is_link_local() && !net.addr().is_loopback())
            {
                nets.push(RtcNetwork {
                    net: netdev::ipnet::IpNet::V4(net),
                    index,
                    kind,
                });
            }
        }
        if full {
            for net in i.ipv6 {
                if net.addr().octets()[0] >> 5 == 1 {
                    nets.push(RtcNetwork {
                        net: netdev::ipnet::IpNet::V6(net),
                        index,
                        kind,
                    });
                }
            }
        }
    }
    nets.sort_by_key(|entry| !matches!(entry.net.addr(), IpAddr::V4(ip) if ip.is_private()));
    nets
}

fn choose(listen: SocketAddr, addresses: impl Iterator<Item = (u8, IpAddr)>) -> Option<SocketAddr> {
    if !listen.ip().is_unspecified() {
        return crate::lan::usable(listen.ip()).then_some(listen);
    }
    addresses
        .filter(|(_, ip)| crate::lan::usable(*ip) && ip.is_ipv4() == listen.is_ipv4())
        .filter(|(_, ip)| !matches!(ip, IpAddr::V4(v) if matches!(v.octets(),[100,64..=127,_,_])))
        .filter(|(_, ip)| !matches!(ip, IpAddr::V6(v) if v.is_unicast_link_local()))
        .min_by_key(|(rank, ip)| {
            (
                *rank,
                match ip {
                    IpAddr::V4(v) if v.is_private() => (0, *ip),
                    IpAddr::V4(v) if v.is_link_local() => (2, *ip),
                    _ => (1, *ip),
                },
            )
        })
        .map(|(_, ip)| SocketAddr::new(ip, listen.port()))
}

// A bridge can own the only usable listener address. Prefer an uplink to
// an isolated virtual switch even when the latter has a lower address.
fn uplink(i: &Interface) -> bool {
    #[cfg(windows)]
    {
        use windows_sys::Win32::{
            NetworkManagement::IpHelper::{FreeMibTable, GetIpForwardTable2, MIB_IPFORWARD_ROW2},
            Networking::WinSock::AF_UNSPEC,
        };
        // A management adapter on an external switch can own a default route
        // even while another interface is preferred. Only use this for ranking.
        let mut table = std::ptr::null_mut();
        unsafe {
            if GetIpForwardTable2(AF_UNSPEC, &mut table) != 0 || table.is_null() {
                return false;
            }
            let rows = std::slice::from_raw_parts(
                std::ptr::addr_of!((*table).Table).cast::<MIB_IPFORWARD_ROW2>(),
                (*table).NumEntries as usize,
            );
            let found = rows
                .iter()
                .any(|r| r.InterfaceIndex == i.index && r.DestinationPrefix.PrefixLength == 0);
            FreeMibTable(table.cast());
            found
        }
    }
    #[cfg(target_os = "linux")]
    {
        let net = std::path::Path::new("/sys/class/net");
        if let Ok(ports) = net.join(&i.name).join("brif").read_dir() {
            return ports
                .flatten()
                .any(|p| net.join(p.file_name()).join("device").exists());
        }
        false
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        let _ = i;
        false
    }
}

fn display(
    listen: SocketAddr,
    adapters: &[Interface],
    is_physical: impl Fn(&Interface) -> bool,
    has_uplink: impl Fn(&Interface) -> bool,
) -> Option<SocketAddr> {
    use InterfaceType::*;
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
            .filter(|i| {
                i.is_up()
                    && i.is_running()
                    && !i.is_loopback()
                    && !i.is_point_to_point()
                    && !tunnel(i)
                    && matches!(
                        i.if_type,
                        Ethernet | GigabitEthernet | Wireless80211 | Bridge
                    )
            })
            .flat_map(|i| {
                let rank = if is_physical(i) {
                    0
                } else if has_uplink(i) {
                    1
                } else {
                    2
                };
                i.ip_addrs().into_iter().map(move |ip| (rank, ip))
            }),
    )
}

pub fn lan_address(listen: SocketAddr) -> Option<String> {
    display(listen, &netdev::get_interfaces(), physical, uplink).map(|a| a.to_string())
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
    fn wildcard_listener_falls_back_to_an_external_switch_but_never_a_tunnel() {
        let listen = "0.0.0.0:42".parse().unwrap();
        let adapter = |kind, addr: &str, index| {
            let mut i = Interface::dummy();
            i.flags = 0x41; // IFF_UP | IFF_RUNNING
            i.if_type = kind;
            i.index = index;
            i.ipv4.push(addr.parse().unwrap());
            i
        };
        let mut all = vec![
            adapter(Tunnel, "10.0.0.1/24", 1),
            adapter(Ethernet, "198.18.1.1/24", 2),
        ];
        assert_eq!(display(listen, &all, |_| false, |i| i.index == 4), None);
        all.push(adapter(Bridge, "10.1.1.1/24", 3));
        assert_eq!(
            display(listen, &all, |_| false, |i| i.index == 4),
            Some("10.1.1.1:42".parse().unwrap())
        );
        all.push(adapter(Ethernet, "192.168.10.4/24", 4));
        assert_eq!(
            display(listen, &all, |_| false, |i| i.index == 4),
            Some("192.168.10.4:42".parse().unwrap())
        );
        all.push(adapter(Wireless80211, "192.168.20.4/24", 5));
        assert_eq!(
            display(
                listen,
                &all,
                |i| i.if_type == Wireless80211,
                |i| i.index == 4
            ),
            Some("192.168.20.4:42".parse().unwrap())
        );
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
                    addresses[..limit].iter().map(|v| (0, v.parse().unwrap()))
                )
                .map(|a| a.ip()),
                expected.map(|idx: usize| addresses[idx].parse().unwrap())
            );
        }
        let explicit = "[2001:db8::1]:42".parse().unwrap();
        assert_eq!(choose(explicit, std::iter::empty()), Some(explicit));
    }

    #[test]
    fn udp_route_summary_distinguishes_matching_and_diverging_interfaces() {
        let local: IpAddr = "192.168.10.4".parse().unwrap();
        let tun_ip: IpAddr = "198.18.0.1".parse().unwrap();
        let aligned = summarize_udp_route(RouteObservation {
            local,
            if_index: 7,
            sys: Some(RouteSample {
                index: 7,
                src: local,
                if_kind: "physical",
                on_link: false,
            }),
            src: Some(RouteSample {
                index: 7,
                src: local,
                if_kind: "physical",
                on_link: false,
            }),
            unbound_src: Some(local),
            bound_ok: true,
            weak_host_send: Some(false),
            weak_host_recv: Some(false),
        });
        assert!(aligned.sys_ok && aligned.sys_same_if && aligned.sys_same_src);
        assert!(aligned.src_ok && aligned.src_same_if && aligned.src_matches_sys_if);
        assert!(aligned.unbound_connect_ok && aligned.unbound_connect_same_src && aligned.bound_connect_ok);
        assert_eq!(aligned.sys_if_kind, "physical");

        let diverged = summarize_udp_route(RouteObservation {
            local,
            if_index: 7,
            sys: Some(RouteSample {
                index: 12,
                src: tun_ip,
                if_kind: "tunnel",
                on_link: false,
            }),
            src: Some(RouteSample {
                index: 7,
                src: local,
                if_kind: "physical",
                on_link: false,
            }),
            unbound_src: Some(tun_ip),
            bound_ok: true,
            weak_host_send: Some(false),
            weak_host_recv: Some(false),
        });
        assert!(diverged.sys_ok && !diverged.sys_same_if && !diverged.sys_same_src);
        assert!(diverged.src_ok && diverged.src_same_if && !diverged.src_matches_sys_if);
        assert!(diverged.unbound_connect_ok && !diverged.unbound_connect_same_src);
        assert_eq!((diverged.sys_if_kind, diverged.src_if_kind), ("tunnel", "physical"));
    }

    #[cfg(windows)]
    #[test]
    fn windows_udp_route_inspection_succeeds_for_loopback_destination() {
        let local = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let dest = SocketAddr::new(local, 3478);
        let check = inspect_udp_route(local, 0, dest).expect("matching IPv4 family should inspect");
        assert!(check.sys_ok);
        assert_eq!(check.sys_if_kind, "loopback");
        assert!(check.sys_same_src);
        assert!(check.src_ok);
        assert!(check.unbound_connect_ok && check.unbound_connect_same_src);
        assert!(check.bound_connect_ok);
        assert!(inspect_udp_route(local, 0, "[::1]:3478".parse().unwrap()).is_none());
    }
}
