//! Wake-on-LAN from the local network. A magic packet is sent from this
//! computer's own physical interfaces to their subnet-directed broadcasts,
//! so it never travels through a tunnel or VPN interface.
//!
//! The packet itself is only a repeated copy of the target MAC address;
//! nothing about it identifies the user, and MAC addresses are never logged.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use deskpane_protocol::PhysicalInterface;
use netdev::{interface::types::InterfaceType, Interface};
use tokio::net::UdpSocket;

/// Names that never belong to a physical adapter on this machine.
const VIRTUAL_NAME_PREFIXES: &[&str] = &[
    "lo", "tun", "utun", "wg", "tailscale", "zt", "docker", "veth", "br-", "virbr", "awdl",
    "llwpan", "gif", "stf", "ppp", "ipsec", "vmnet", "vnic", "hyperv", "tap", "ztna",
];

/// Parse a lowercase colon-separated MAC address, as recorded from a Host.
pub fn parse_mac(text: &str) -> Option<[u8; 6]> {
    let parts: Vec<&str> = text.split(':').collect();
    if parts.len() != 6 {
        return None;
    }
    let mut octets = [0u8; 6];
    for (i, part) in parts.iter().enumerate() {
        if part.len() != 2 {
            return None;
        }
        octets[i] = u8::from_str_radix(part, 16).ok()?;
    }
    if octets == [0; 6] || octets == [0xff; 6] {
        return None;
    }
    Some(octets)
}

/// The 102-byte magic packet: six `0xFF` bytes, then the target MAC sixteen
/// times.
pub fn magic_packet(mac: [u8; 6]) -> Vec<u8> {
    let mut packet = vec![0xff; 6];
    for _ in 0..16 {
        packet.extend_from_slice(&mac);
    }
    packet
}

/// The directed broadcast of an IPv4 subnet, e.g. `192.168.1.10/24` becomes
/// `192.168.1.255`.
pub fn subnet_broadcast(address: Ipv4Addr, prefix_len: u8) -> Option<Ipv4Addr> {
    if prefix_len > 32 {
        return None;
    }
    let host_bits = 32 - prefix_len;
    let mask = if host_bits == 32 { 0 } else { u32::MAX << host_bits };
    let broadcast = (u32::from(address) & mask) | !mask;
    Some(Ipv4Addr::from(broadcast))
}

/// Friendly names of virtual adapters, which carry no useful prefix on
/// Windows (where the system name is a GUID).
const VIRTUAL_FRIENDLY_NAMES: &[&str] = &[
    "vEthernet", "Tailscale", "WireGuard", "TAP", "VPN", "VirtualBox", "VMware", "Hyper-V",
];

fn virtual_friendly_name(interface: &Interface) -> bool {
    interface.friendly_name.as_deref().is_some_and(|name| {
        VIRTUAL_FRIENDLY_NAMES.iter().any(|prefix| name.to_lowercase().starts_with(&prefix.to_lowercase()))
    })
}

/// Local physical interfaces with a private IPv4 address, each as a source
/// address and its subnet broadcast. Tunnel and VPN interfaces are excluded
/// so the wake packet stays on the local network.
pub fn local_lan_senders(interfaces: &[Interface]) -> Vec<(Ipv4Addr, Ipv4Addr)> {
    interfaces
        .iter()
        .filter(|i| {
            i.is_up()
                && !i.is_loopback()
                && !i.is_point_to_point()
                && !i.is_tun()
                && !virtual_friendly_name(i)
                && !VIRTUAL_NAME_PREFIXES.iter().any(|prefix| i.name.starts_with(prefix))
                && matches!(
                    i.if_type,
                    InterfaceType::Ethernet
                        | InterfaceType::Wireless80211
                        | InterfaceType::GigabitEthernet
                        | InterfaceType::FastEthernetT
                        | InterfaceType::Unknown
                )
        })
        .flat_map(|i| {
            i.ipv4
                .iter()
                .filter(|net| net.addr().is_private())
                .filter_map(|net| subnet_broadcast(net.addr(), net.prefix_len()).map(|b| (net.addr(), b)))
        })
        .collect()
}

/// Sends the wake packet for every recorded interface from every local
/// physical interface. One bad sender never stops the rest; the wake
/// succeeds as soon as at least one packet goes out.
pub async fn wake(interfaces: Vec<PhysicalInterface>) -> Result<usize, ()> {
    let targets: Vec<[u8; 6]> = interfaces
        .iter()
        .filter_map(|i| parse_mac(&i.mac_address))
        .collect();
    if targets.is_empty() {
        return Err(());
    }
    let senders = local_lan_senders(&netdev::get_interfaces());
    if senders.is_empty() {
        return Err(());
    }
    let mut sent = 0;
    for (source, broadcast) in senders {
        sent += send_from_sender(source, broadcast, &targets).await;
    }
    if sent == 0 {
        Err(())
    } else {
        Ok(sent)
    }
}

/// Sends two copies of the packet for each target from one sender.
/// A bind or send failure counts as zero and never aborts the others.
async fn send_from_sender(source: Ipv4Addr, broadcast: Ipv4Addr, targets: &[[u8; 6]]) -> usize {
    let Ok(socket) = UdpSocket::bind((IpAddr::V4(source), 0)).await else {
        return 0;
    };
    if socket.set_broadcast(true).is_err() {
        return 0;
    }
    let mut sent = 0;
    for mac in targets {
        for _ in 0..2 {
            if socket
                .send_to(&magic_packet(*mac), SocketAddr::new(IpAddr::V4(broadcast), 9))
                .await
                .is_ok()
            {
                sent += 1;
            }
        }
    }
    sent
}

#[cfg(test)]
mod tests {
    use super::*;
    use netdev::{interface::interface::Interface, ipnet::Ipv4Net};
    use std::str::FromStr;

    fn up_flags() -> u32 {
        #[cfg(unix)]
        {
            0x1 | 0x40
        }
        #[cfg(windows)]
        {
            0x1
        }
    }

    fn iface(name: &str, if_type: InterfaceType, ipv4: &[&str]) -> Interface {
        let mut i = Interface::dummy();
        i.name = name.into();
        i.if_type = if_type;
        i.flags = up_flags();
        i.ipv4 = ipv4
            .iter()
            .map(|net| Ipv4Net::from_str(net).unwrap())
            .collect();
        i
    }

    #[test]
    fn magic_packet_is_six_ff_then_sixteen_copies() {
        let packet = magic_packet([0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xff]);
        assert_eq!(packet.len(), 102);
        assert!(packet[..6].iter().all(|b| *b == 0xff));
        for copy in 0..16 {
            assert_eq!(&packet[6 + copy * 6..12 + copy * 6], &[0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xff]);
        }
    }

    #[test]
    fn mac_parsing_rejects_bad_shapes() {
        assert_eq!(parse_mac("aa:bb:cc:dd:ee:ff"), Some([0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xff]));
        for bad in ["", "aa:bb:cc", "aa:bb:cc:dd:ee:ff:00", "zz:bb:cc:dd:ee:ff", "a:bb:cc:dd:ee:ff", "00:00:00:00:00:00", "ff:ff:ff:ff:ff:ff"] {
            assert_eq!(parse_mac(bad), None, "{bad}");
        }
    }

    #[test]
    fn subnet_broadcast_masks_the_host_bits() {
        assert_eq!(subnet_broadcast(Ipv4Addr::new(192, 168, 1, 10), 24), Some(Ipv4Addr::new(192, 168, 1, 255)));
        assert_eq!(subnet_broadcast(Ipv4Addr::new(10, 0, 0, 5), 8), Some(Ipv4Addr::new(10, 255, 255, 255)));
        assert_eq!(subnet_broadcast(Ipv4Addr::new(172, 16, 5, 4), 12), Some(Ipv4Addr::new(172, 31, 255, 255)));
        assert_eq!(subnet_broadcast(Ipv4Addr::new(192, 168, 1, 10), 33), None);
    }

    #[test]
    fn only_physical_private_interfaces_are_senders() {
        let interfaces = vec![
            iface("eth0", InterfaceType::Ethernet, &["192.168.1.10/24"]),
            iface("wlan0", InterfaceType::Wireless80211, &["10.0.0.2/8"]),
            iface("tun0", InterfaceType::Tunnel, &["10.8.0.2/24"]),
            iface("wg0", InterfaceType::Unknown, &["10.9.0.2/24"]),
            iface("lo", InterfaceType::Loopback, &["127.0.0.1/8"]),
            iface("eth9", InterfaceType::Ethernet, &["8.8.8.8/24"]),
        ];
        let senders = local_lan_senders(&interfaces);
        assert_eq!(
            senders,
            vec![
                (Ipv4Addr::new(192, 168, 1, 10), Ipv4Addr::new(192, 168, 1, 255)),
                (Ipv4Addr::new(10, 0, 0, 2), Ipv4Addr::new(10, 255, 255, 255)),
            ]
        );
    }

    #[test]
    fn virtual_friendly_names_are_not_senders() {
        let mut veth = iface("9c5c0e1e-0000-4000-8000-000000000001", InterfaceType::Ethernet, &["192.168.1.20/24"]);
        veth.friendly_name = Some("vEthernet (WSL)".into());
        let mut tailscale = iface("9c5c0e1e-0000-4000-8000-000000000002", InterfaceType::Ethernet, &["100.64.0.2/10"]);
        tailscale.friendly_name = Some("Tailscale".into());
        let mut tap = iface("9c5c0e1e-0000-4000-8000-000000000003", InterfaceType::Ethernet, &["10.0.0.2/24"]);
        tap.friendly_name = Some("TAP-Windows Adapter".into());
        let senders = local_lan_senders(&[veth, tailscale, tap]);
        assert!(senders.is_empty());
    }

    #[tokio::test]
    async fn a_bad_sender_does_not_stop_the_next_one() {
        // 192.0.2.1 cannot be bound here; loopback always can.
        assert_eq!(send_from_sender(Ipv4Addr::new(192, 0, 2, 1), Ipv4Addr::new(192, 0, 2, 255), &[[0xaa; 6]]).await, 0);
        assert_eq!(send_from_sender(Ipv4Addr::new(127, 0, 0, 1), Ipv4Addr::new(127, 0, 0, 255), &[[0xaa; 6]]).await, 2);
    }
}
