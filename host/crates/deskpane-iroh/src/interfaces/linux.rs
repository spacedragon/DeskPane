//! Query a single route and its resolved neighbour. No table dumps or probes.
use netlink_packet_core::{NetlinkMessage, NetlinkPayload, NLM_F_REQUEST};
use netlink_packet_route::{
    neighbour::{
        NeighbourAddress, NeighbourAttribute as N, NeighbourMessage,
        NeighbourState::{Delay, Permanent, Probe, Reachable, Stale},
    },
    route::{RouteAddress, RouteAttribute as R, RouteMessage, RouteType},
    AddressFamily, RouteNetlinkMessage as Message,
};
use netlink_sys::{protocols::NETLINK_ROUTE, Socket, SocketAddr};
use std::net::Ipv4Addr;

fn query(request: Message) -> Option<Message> {
    // RTM_GETROUTE and RTM_GETNEIGH enqueue a single response synchronously.
    // Use a fresh nonblocking socket and accept replies only from the kernel.
    let socket = Socket::new(NETLINK_ROUTE).ok()?;
    socket.set_non_blocking(true).ok()?;
    let mut packet = NetlinkMessage::from(request);
    packet.header.flags = NLM_F_REQUEST;
    packet.finalize();
    let mut buf = vec![0; packet.buffer_len()];
    packet.serialize(&mut buf);
    socket.send_to(&buf, &SocketAddr::new(0, 0), 0).ok()?;
    let mut response = [0; 4096];
    let (size, sender) = socket.recv_from(&mut &mut response[..], 0).ok()?;
    if sender.port_number() != 0 {
        return None;
    }
    match NetlinkMessage::deserialize(&response[..size]).ok()?.payload {
        NetlinkPayload::InnerMessage(reply) => Some(reply),
        _ => None,
    }
}

fn direct(route: &RouteMessage, local: Ipv4Addr, index: u32) -> bool {
    route.header.kind == RouteType::Unicast
        && route.attributes.contains(&R::Oif(index))
        && route
            .attributes
            .contains(&R::PrefSource(RouteAddress::Inet(local)))
        && !route.attributes.iter().any(|a| {
            matches!(
                a,
                R::Gateway(_)
                    | R::Via(_)
                    | R::MultiPath(_)
                    | R::Encap(_)
                    | R::EncapType(_)
                    | R::NhId(_)
            )
        })
}

pub(super) fn check(peer: Ipv4Addr, local: Ipv4Addr, index: u32, neighbor: bool) -> bool {
    let mut route = RouteMessage::default();
    route.header.address_family = AddressFamily::Inet;
    route.header.destination_prefix_length = 32;
    route
        .attributes
        .push(R::Destination(RouteAddress::Inet(peer)));
    let Some(Message::NewRoute(reply)) = query(Message::GetRoute(route)) else {
        return false;
    };
    if !direct(&reply, local, index) {
        return false;
    }
    if !neighbor {
        return true;
    }
    let mut entry = NeighbourMessage::default();
    entry.header.family = AddressFamily::Inet;
    entry.header.ifindex = index;
    let dst = N::Destination(NeighbourAddress::Inet(peer));
    entry.attributes.push(dst.clone());
    let Some(Message::NewNeighbour(reply)) = query(Message::GetNeighbour(entry)) else {
        return false;
    };
    reply.header.ifindex == index
        && matches!(
            reply.header.state,
            Reachable | Stale | Delay | Probe | Permanent
        )
        && reply.attributes.contains(&dst)
        && reply
            .attributes
            .iter()
            .any(|a| matches!(a, N::LinkLayerAddress(mac) if crate::pcm::unicast(mac)))
}

#[test]
fn same_source_via_a_gateway_is_not_direct() {
    let local = Ipv4Addr::new(192, 168, 10, 4);
    let mut route = RouteMessage::default();
    route.header.kind = RouteType::Unicast;
    route.attributes = vec![R::Oif(7), R::PrefSource(RouteAddress::Inet(local))];
    assert!(direct(&route, local, 7));
    assert!(!direct(&route, local, 8));
    route
        .attributes
        .push(R::Gateway(RouteAddress::Inet(Ipv4Addr::new(
            192, 168, 10, 1,
        ))));
    assert!(!direct(&route, local, 7));
}
