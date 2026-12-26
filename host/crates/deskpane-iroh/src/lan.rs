//! LAN announcements are IP hints only. Never install the raw legacy resolver:
//! it accepts relay URLs supplied by untrusted multicast peers.
use crate::{interfaces, EndpointAddr, EndpointId, EndpointTicket, SecretKey, SERVICE};
use deskpane_i18n as tr;
use iroh::{
    address_lookup::{AddrFilter, AddressLookup, Error, Item},
    TransportAddr,
};
use iroh_mdns_address_lookup::{DiscoveryEvent, MdnsAddressLookup};
use mdns_sd::{IfKind, IfPredicate, ScopedIp, ServiceDaemon, ServiceEvent, ServiceInfo};
use n0_future::{boxed::BoxStream, StreamExt};
use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet},
    net::{IpAddr, SocketAddr, SocketAddrV6},
    time::{Duration, SystemTime},
};

// The original service uses zero-TTL SRV announcements without DNS-SD PTR records.
// Keep the two wire formats in separate namespaces during rolling upgrades.
const DNS_SD: &str = "_deskpane-v2._udp.local.";
const REFRESH: Duration = Duration::from_secs(3);

pub(crate) fn usable(ip: IpAddr) -> bool {
    let ip = ip.to_canonical();
    !ip.is_loopback()
        && !ip.is_unspecified()
        && !ip.is_multicast()
        && !matches!(ip, IpAddr::V4(v) if v.is_broadcast() || matches!(v.octets(), [198, 18 | 19, _, _]))
}

/// Addresses of every network this computer is on, without proxies' placeholder
/// ranges. They differ after a change of network. Blocks briefly.
pub fn networks() -> BTreeSet<IpAddr> {
    netdev::get_interfaces()
        .into_iter()
        .filter(|i| i.is_up() && !i.is_loopback())
        .flat_map(|i| i.ip_addrs())
        .filter(|ip| usable(*ip) && !link_local(*ip))
        .collect()
}

fn link_local(ip: IpAddr) -> bool {
    matches!(ip, IpAddr::V6(v) if v.is_unicast_link_local())
}

fn announcement_ips(adapters: Vec<netdev::Interface>) -> BTreeSet<IpAddr> {
    adapters
        .into_iter()
        .filter(|i| i.is_up() && !i.is_loopback() && !interfaces::tunnel(i))
        .flat_map(|i| i.ip_addrs())
        .filter(|ip| usable(*ip))
        .collect()
}

/// Automatic, portable Host tickets only. Do not filter user-entered tickets.
pub fn public_routes(mut addr: EndpointAddr) -> EndpointAddr {
    if crate::loopback_only() {
        return addr;
    }
    addr.addrs.retain(|a| match a {
        TransportAddr::Ip(sa) => usable(sa.ip()) && !link_local(sa.ip()),
        _ => a.is_relay(),
    });
    addr
}

fn daemon() -> mdns_sd::Result<ServiceDaemon> {
    let daemon = ServiceDaemon::new()?;
    // The predicate is evaluated for new interfaces too. Never select by default route.
    daemon.disable_interface(IfKind::Predicate(IfPredicate::new(|i| {
        !announcement_ips(netdev::get_interfaces()).contains(&i.ip())
    })))?;
    daemon.set_ip_check_interval(REFRESH.as_secs() as u32)?;
    Ok(daemon)
}

fn legacy(id: EndpointId, advertise: bool) -> Result<MdnsAddressLookup, String> {
    MdnsAddressLookup::builder()
        .service_name(SERVICE)
        .advertise(advertise)
        .addr_filter(AddrFilter::new(|routes| {
            let local = announcement_ips(netdev::get_interfaces());
            let ips = routes.iter().filter(
                |a| matches!(a, TransportAddr::Ip(sa) if local.contains(&sa.ip()) && !link_local(sa.ip())),
            );
            Cow::Owned(ips.cloned().collect())
        }))
        .build(id)
        .map_err(|e| e.to_string())
}

struct Daemon(ServiceDaemon);
impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.shutdown();
    }
}

pub struct LanPublisher(tokio::task::JoinHandle<()>);
impl Drop for LanPublisher {
    fn drop(&mut self) {
        self.0.abort();
    }
}

fn register(id: EndpointId, name: &str, bound: &[SocketAddr]) -> mdns_sd::Result<Daemon> {
    let daemon = Daemon(daemon()?);
    let label = data_encoding::BASE32_NOPAD
        .encode(id.as_bytes())
        .to_ascii_lowercase();
    let name = clean(name);
    for sa in bound {
        // Ephemeral IPv4 and IPv6 ports can differ. Each SRV has just one port.
        let family = if sa.is_ipv4() { "4" } else { "6" };
        let instance = format!("{label}-{family}");
        let props = [("name", name.as_str())];
        let mut info = ServiceInfo::new(
            DNS_SD,
            &instance,
            &format!("{instance}.local."),
            "",
            sa.port(),
            &props[..],
        )?
        .enable_addr_auto();
        info.set_interfaces(vec![if sa.is_ipv4() {
            IfKind::IPv4
        } else {
            IfKind::IPv6
        }]);
        info.set_host_ttl(30)?;
        info.set_other_ttl(30)?;
        daemon.0.register(info)?;
    }
    Ok(daemon)
}

fn resumed(last: &mut SystemTime) -> bool {
    let now = SystemTime::now();
    let gap = now.duration_since(*last);
    *last = now;
    gap.map_or(true, |d| d > REFRESH * 3)
}

// Wall time includes suspend on platforms where monotonic timers pause.
pub fn advertise(endpoint: &iroh::Endpoint, name: String) -> Result<LanPublisher, String> {
    if crate::loopback_only() {
        return Err("loopback only".into());
    }
    let endpoint = endpoint.clone();
    let initial =
        register(endpoint.id(), &name, &endpoint.bound_sockets()).map_err(|e| e.to_string())?;
    Ok(LanPublisher(tokio::spawn(async move {
        let mut _registration = initial;
        let mut last = SystemTime::now();
        loop {
            tokio::time::sleep(REFRESH).await;
            if resumed(&mut last) {
                endpoint.network_change().await;
                if let Ok(next) = register(endpoint.id(), &name, &endpoint.bound_sockets()) {
                    _registration = next;
                }
            }
        }
    })))
}

#[derive(Debug, Clone)]
pub struct LanHost {
    pub name: String,
    pub ticket: String,
    pub nearby: bool,
}

fn clean(name: &str) -> String {
    name.chars().filter(|c| !c.is_control()).take(32).collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Source {
    V4,
    V6,
    Legacy,
}
#[derive(Clone, Debug, PartialEq, Eq)]
struct Hint {
    name: String,
    addresses: BTreeSet<SocketAddr>,
}
type Change = (EndpointId, Source, Option<Hint>);

fn scoped(ip: IpAddr, port: u16, index: u32) -> Option<SocketAddr> {
    if !usable(ip) || port == 0 {
        return None;
    }
    match ip {
        IpAddr::V6(v) if v.is_unicast_link_local() => {
            (index != 0).then(|| SocketAddr::V6(SocketAddrV6::new(v, port, 0, index)))
        }
        _ => Some(SocketAddr::new(ip, port)),
    }
}

fn dns_change(event: ServiceEvent) -> Option<Change> {
    let (full, service) = match event {
        ServiceEvent::ServiceResolved(s) => (s.fullname.clone(), Some(s)),
        ServiceEvent::ServiceRemoved(_, full) => (full, None),
        _ => return None,
    };
    let (label, family) = full
        .strip_suffix(DNS_SD)?
        .strip_suffix('.')?
        .rsplit_once('-')?;
    let source = match family {
        "4" => Source::V4,
        "6" => Source::V6,
        _ => return None,
    };
    let id = label.parse().ok()?;
    let hint = service.map(|s| Hint {
        name: clean(s.get_property_val_str("name").unwrap_or_default()),
        addresses: s
            .addresses
            .iter()
            .filter(|ip| ip.is_ipv4() == (source == Source::V4))
            .filter_map(|ip| {
                let index = match ip {
                    ScopedIp::V6(v) => v.scope_id().index,
                    _ => 0,
                };
                scoped(ip.to_ip_addr(), s.port, index)
            })
            .take(32)
            .collect(),
    });
    Some((id, source, hint))
}

fn legacy_change(event: DiscoveryEvent) -> Option<Change> {
    match event {
        DiscoveryEvent::Discovered { endpoint_info, .. } => {
            let a = endpoint_info.to_endpoint_addr();
            let addresses = a
                .ip_addrs()
                .filter_map(|sa| scoped(sa.ip(), sa.port(), 0))
                .take(32)
                .collect();
            let name = endpoint_info
                .data
                .user_data()
                .map(|n| clean(n.as_ref()))
                .unwrap_or_default();
            Some((a.id, Source::Legacy, Some(Hint { name, addresses })))
        }
        DiscoveryEvent::Expired { endpoint_id } => Some((endpoint_id, Source::Legacy, None)),
        _ => None,
    }
}

#[derive(Default)]
struct Hosts(BTreeMap<EndpointId, BTreeMap<Source, Hint>>);
impl Hosts {
    fn apply(&mut self, (id, source, hint): Change) -> Option<(EndpointId, Option<Hint>)> {
        if self.0.len() >= 128 && !self.0.contains_key(&id) {
            return None;
        }
        let sources = self.0.entry(id).or_default();
        let before = Self::merged(sources);
        if let Some(h) = hint.filter(|h| !h.addresses.is_empty()) {
            sources.insert(source, h);
        } else {
            sources.remove(&source);
        }
        let after = Self::merged(sources);
        if sources.is_empty() {
            self.0.remove(&id);
        }
        (before != after).then_some((id, after))
    }
    fn merged(sources: &BTreeMap<Source, Hint>) -> Option<Hint> {
        let name = sources.values().next()?.name.clone();
        let addresses = sources
            .values()
            .flat_map(|h| h.addresses.iter().copied())
            .collect();
        Some(Hint { name, addresses })
    }
}

fn changes(
    local: EndpointId,
    target: Option<EndpointId>,
) -> BoxStream<Result<(EndpointId, Option<Hint>), String>> {
    Box::pin(async_stream::try_stream! {
        loop {
            let service = daemon().ok().map(Daemon);
            let dns = service.as_ref().and_then(|s| s.0.browse(DNS_SD).ok());
            let old = legacy(local, false).ok();
            let mut legacy_events = match &old {
                Some(l) => Some(l.subscribe().await),
                None => None,
            };
            if dns.is_none() && legacy_events.is_none() {
                Err(tr::discovery_failed().to_string())?;
            }
            let mut hosts = Hosts::default();
            let mut last = SystemTime::now();
            let mut timer = tokio::time::interval(REFRESH);
            loop {
                let change = tokio::select! {
                    Some(Ok(e)) = async { Some(dns.as_ref()?.recv_async().await) },
                        if dns.is_some() => dns_change(e),
                    Some(e) = async { legacy_events.as_mut()?.next().await },
                        if legacy_events.is_some() => legacy_change(e),
                    _ = timer.tick() => {
                        if resumed(&mut last) { break; }
                        continue;
                    }
                };
                let Some(c) = change else { continue };
                if c.0 == local || target.is_some_and(|id| id != c.0) {
                    continue;
                }
                if let Some(update) = hosts.apply(c) {
                    yield update;
                }
            }
            for id in hosts.0.into_keys() {
                yield (id, None);
            }
        }
    })
}

pub async fn browse(mut update: impl FnMut(EndpointId, Option<LanHost>)) -> Result<(), String> {
    if crate::loopback_only() {
        return Err("loopback only".into());
    }
    let mut events = changes(SecretKey::generate().public(), None);
    while let Some(event) = events.next().await {
        let (id, h) = event?;
        update(
            id,
            h.map(|hint| {
                let nets: Vec<_> = interfaces::networks().collect();
                discovered(id, hint, &nets)
            }),
        );
    }
    Ok(())
}

// Keep ordinary presence and connection hints even when only IPv6 has arrived.
fn discovered(id: EndpointId, hint: Hint, nets: &[interfaces::Network]) -> LanHost {
    let nearby = hint
        .addresses
        .iter()
        .any(|sa| interfaces::source(*sa, nets, false).is_some());
    let addr = EndpointAddr::from_parts(id, hint.addresses.into_iter().map(TransportAddr::Ip));
    LanHost {
        name: hint.name,
        ticket: EndpointTicket::new(addr).to_string(),
        nearby,
    }
}

#[derive(Debug)]
pub struct LanLookup {
    id: EndpointId,
    publisher: Option<MdnsAddressLookup>,
}
pub fn mdns(id: EndpointId, advertise: bool) -> Result<LanLookup, String> {
    if crate::loopback_only() {
        return Err("loopback only".into());
    }
    Ok(LanLookup {
        id,
        publisher: advertise.then(|| legacy(id, true)).transpose()?,
    })
}
impl AddressLookup for LanLookup {
    fn publish(&self, data: &iroh::address_lookup::EndpointData) {
        if let Some(p) = &self.publisher {
            p.publish(data);
        }
    }
    fn resolve(&self, id: EndpointId) -> Option<BoxStream<Result<Item, Error>>> {
        if self.publisher.is_some() {
            return None;
        }
        let mut events = changes(self.id, Some(id));
        Some(Box::pin(async_stream::stream! {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
            while let Ok(Some(Ok((_, hint)))) = tokio::time::timeout_at(deadline, events.next()).await {
                if let Some(h) = hint {
                    let addr = EndpointAddr::from_parts(id, h.addresses.into_iter().map(TransportAddr::Ip));
                    yield Ok(Item::new(addr.into(), "deskpane-lan", None));
                }
            }
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hint(ips: &[&str]) -> Option<Hint> {
        Some(Hint {
            name: "test".into(),
            addresses: ips
                .iter()
                .filter_map(|ip| scoped(ip.parse().unwrap(), 39450, 7))
                .collect(),
        })
    }

    #[test]
    fn mixed_interfaces_publish_only_usable_non_tunnel_hints() {
        use netdev::interface::types::InterfaceType::*;
        let mut physical = netdev::Interface::dummy();
        physical.if_type = Ethernet;
        physical.flags = 1; // IFF_UP
        physical.ipv4 = [
            "192.168.10.6/24",
            "198.19.1.2/24",
            "169.254.1.2/16",
            "192.0.2.5/24",
        ]
        .map(|s| s.parse().unwrap())
        .to_vec();
        physical.ipv6.push("2001:db8::2/64".parse().unwrap());
        let mut tunnel = physical.clone();
        tunnel.if_type = Tunnel;
        tunnel.ipv4 = vec![
            "10.1.1.1/24".parse().unwrap(),
            "100.64.1.2/32".parse().unwrap(),
        ];
        assert!(announcement_ips(vec![tunnel.clone()]).is_empty());
        assert_eq!(
            announcement_ips(vec![tunnel, physical]),
            ["192.168.10.6", "169.254.1.2", "192.0.2.5", "2001:db8::2"]
                .map(|s| s.parse().unwrap())
                .into()
        );
    }

    #[test]
    fn new_presence_hints_replace_stale_addresses_without_nearby_eligibility() {
        let id = SecretKey::generate().public();
        let mut hosts = Hosts::default();
        for ip in ["192.0.2.5", "169.254.1.2", "2001:db8::2"] {
            let (_, Some(h)) = hosts.apply((id, Source::Legacy, hint(&[ip]))).unwrap() else {
                panic!()
            };
            let host = discovered(id, h, &[]);
            assert!(!host.nearby);
            let addr = crate::parse_ticket(&host.ticket).unwrap();
            assert_eq!(addr.id, id);
            assert_eq!(
                addr.ip_addrs().map(|a| a.ip()).collect::<Vec<_>>(),
                [ip.parse::<IpAddr>().unwrap()]
            );
        }
    }

    #[test]
    fn ethernet_wifi_tun_switch_and_expiry() {
        let id = SecretKey::generate().public();
        let mut seen = Hosts::default();
        let dual = hint(&["198.18.0.1", "192.168.1.2", "192.168.2.2", "192.168.1.2"]);
        let (_, Some(first)) = seen.apply((id, Source::V4, dual.clone())).unwrap() else {
            panic!()
        };
        assert_eq!(first.addresses.len(), 2);
        assert!(seen.apply((id, Source::V4, dual)).is_none());
        let (_, Some(mixed)) = seen
            .apply((id, Source::V6, hint(&["fe80::1", "fd00::2"])))
            .unwrap()
        else {
            panic!()
        };
        assert_eq!(mixed.addresses.len(), 4);
        assert!(mixed
            .addresses
            .contains(&"[fe80::1%7]:39450".parse().unwrap()));
        let (_, Some(switched)) = seen
            .apply((id, Source::V4, hint(&["192.168.3.2"])))
            .unwrap()
        else {
            panic!()
        };
        assert_eq!(switched.addresses.len(), 3);
        assert!(!switched
            .addresses
            .contains(&"192.168.1.2:39450".parse().unwrap()));
        assert!(seen.apply((id, Source::V4, None)).unwrap().1.is_some());
        assert!(seen.apply((id, Source::V6, None)).unwrap().1.is_none());
        assert!(seen.0.is_empty());
        assert!(scoped("fe80::1".parse().unwrap(), 39450, 0).is_none());
        assert!(resumed(&mut (SystemTime::now() - Duration::from_secs(600))));
    }

    #[test]
    fn untrusted_legacy_discovery_cannot_add_relay_or_proxy() {
        let id = SecretKey::generate().public();
        let addr = EndpointAddr::new(id)
            .with_ip_addr("198.18.0.1:39450".parse().unwrap())
            .with_ip_addr("100.90.1.1:39450".parse().unwrap())
            .with_relay_url("https://example.org".parse().unwrap());
        let event = DiscoveryEvent::Discovered {
            endpoint_info: addr.clone().into(),
            last_updated: None,
        };
        let (_, _, Some(h)) = legacy_change(event).unwrap() else {
            panic!()
        };
        assert_eq!(
            h.addresses,
            BTreeSet::from(["100.90.1.1:39450".parse().unwrap()])
        );
        assert_eq!(public_routes(addr.clone()).ip_addrs().count(), 1);
        assert_eq!(public_routes(addr).relay_urls().count(), 1);
    }

    #[tokio::test]
    #[ignore = "needs a multicast-enabled IPv4 LAN"]
    async fn dns_sd_without_legacy_announcements() {
        let id = SecretKey::generate().public();
        let listen = Daemon(daemon().unwrap());
        let rx = listen.0.browse(DNS_SD).unwrap();
        let _publisher = register(
            id,
            "Test",
            &[
                "0.0.0.0:42222".parse().unwrap(),
                "[::]:42223".parse().unwrap(),
            ],
        )
        .unwrap();
        let mdns_sd::DaemonStatus::Running(state) =
            listen.0.status().unwrap().recv_async().await.unwrap()
        else {
            panic!()
        };
        for interface in state.enabled_intfs() {
            let joined = |m: Option<&mdns_sd::Membership>| m.is_some_and(|g| g.is_joined());
            println!(
                "interface index={} multicast v4={} v6={}",
                interface.index(),
                joined(interface.ipv4()),
                joined(interface.ipv6())
            );
            for group in [interface.ipv4(), interface.ipv6()].into_iter().flatten() {
                assert!(group.addrs().iter().all(|ip| usable(*ip)));
            }
        }
        tokio::time::timeout(Duration::from_secs(12), async {
            loop {
                if let Some((found, source, Some(h))) = dns_change(rx.recv_async().await.unwrap()) {
                    if found != id {
                        continue;
                    }
                    assert_eq!(h.name, "Test");
                    assert!(!h.addresses.is_empty());
                    assert!(h
                        .addresses
                        .iter()
                        .all(|a| a.port() == if source == Source::V4 { 42222 } else { 42223 }));
                    if source == Source::V4 {
                        break;
                    }
                }
            }
        })
        .await
        .unwrap();
    }
}
