//! Whether a paired Host can be reached, without opening a session.
//!
//! The check ends after the encrypted handshake, which proves that the Host
//! holding the paired key answered. A proxy or TUN that accepts every address
//! cannot do that. No Hello is sent, so the Host sees no visitor, starts
//! nothing and shows no notice. A fresh identity is used each time, so the
//! check never competes with a session for this device's slot on a relay.

use std::{sync::Arc, time::Duration};

use deskpane_iroh::{
    ALPN, ALPN_V2, Endpoint, EndpointAddr, PREFIX, RelayMode, iroh::endpoint::presets,
    parse_ticket,
};

use super::{HostTransport as _, TlsTcpTransport, TransportTarget};
use crate::model::store::PairedHostRecord;

const WAIT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reach {
    /// The paired Host itself answered just now.
    Online,
    /// The network works, but the Host did not answer on any known route.
    NotFound,
    /// This computer could not even ask.
    Unknown,
}

pub struct Target {
    pub host: PairedHostRecord,
    /// Ticket from a current LAN announcement of the same Host.
    pub hint: Option<String>,
}

impl Target {
    /// Where the check looks for a QUIC Host: the saved address and what the
    /// same key announced since. Dial it with the paired key pinned.
    pub fn address(&self) -> Option<String> {
        route(self).map(|addr| format!("{PREFIX}{}", deskpane_iroh::EndpointTicket::new(addr)))
    }
}

/// Announcements only add addresses. They cannot name another key or a relay.
fn route(target: &Target) -> Option<EndpointAddr> {
    let mut addr = parse_ticket(target.host.address.strip_prefix(PREFIX)?).ok()?;
    if let Some(hint) = target.hint.as_deref().and_then(|t| parse_ticket(t).ok())
        && hint.id == addr.id
    {
        addr.addrs.extend(hint.addrs.into_iter().filter(|a| a.is_ip()));
    }
    (addr.id.to_string() == target.host.cert_fingerprint).then_some(addr)
}

/// Checks every Host at once and reports each result as soon as it is known.
pub async fn check(targets: Vec<Target>, report: impl Fn(String, Reach) + Send + Sync + 'static) {
    let connected = deskpane_iroh::loopback_only()
        || tokio::task::spawn_blocking(|| !deskpane_iroh::networks().is_empty())
            .await
            .unwrap_or(true);
    let routes: Vec<_> = targets.iter().map(route).collect();
    let relays: Vec<_> = routes
        .iter()
        .flatten()
        .flat_map(|addr| addr.relay_urls().cloned())
        .collect();
    let endpoint = if connected && routes.iter().any(Option::is_some) {
        bind(relays).await
    } else {
        None
    };
    let report = Arc::new(report);
    let mut checks = tokio::task::JoinSet::new();
    for (target, route) in targets.into_iter().zip(routes) {
        let (endpoint, report) = (endpoint.clone(), report.clone());
        checks.spawn(async move {
            let reach = match route {
                _ if !connected => Reach::Unknown,
                Some(addr) => quic(endpoint, addr).await,
                None if target.host.address.starts_with(PREFIX) => Reach::Unknown,
                None => tls(&target.host).await,
            };
            report(target.host.host_id, reach);
        });
    }
    while checks.join_next().await.is_some() {}
    if let Some(endpoint) = endpoint {
        endpoint.close().await;
    }
}

async fn bind(relays: Vec<deskpane_iroh::RelayUrl>) -> Option<Endpoint> {
    let mode = if relays.is_empty() {
        RelayMode::Disabled
    } else {
        RelayMode::custom(relays)
    };
    deskpane_iroh::confine(Endpoint::builder(presets::Minimal), mode, 0)
        .ok()?
        .bind()
        .await
        .ok()
}

async fn quic(endpoint: Option<Endpoint>, addr: EndpointAddr) -> Reach {
    let Some(endpoint) = endpoint else {
        return Reach::Unknown;
    };
    let relayed = addr.relay_urls().next().is_some();
    let dial = async {
        match endpoint.connect(addr.clone(), ALPN_V2).await {
            Ok(connection) => Some(connection),
            // Hosts of early versions only speak the first protocol.
            Err(_) => endpoint.connect(addr, ALPN).await.ok(),
        }
    };
    if let Ok(Some(connection)) = tokio::time::timeout(WAIT, dial).await {
        connection.close(0u32.into(), b"reachable");
        return Reach::Online;
    }
    // Away from home only the relay can tell, and it must be reachable itself.
    if relayed
        && !deskpane_iroh::loopback_only()
        && tokio::time::timeout(Duration::from_millis(200), endpoint.online())
            .await
            .is_err()
    {
        return Reach::Unknown;
    }
    Reach::NotFound
}

async fn tls(host: &PairedHostRecord) -> Reach {
    let mut target = TransportTarget::new(
        host.address.clone(),
        host.port,
        Some(host.cert_fingerprint.clone()),
    );
    if target.expected_fingerprint.is_none() {
        return Reach::Unknown;
    }
    target.connect_timeout = WAIT;
    match tokio::time::timeout(WAIT, TlsTcpTransport.connect(&target)).await {
        Ok(Ok(_)) => Reach::Online,
        _ => Reach::NotFound,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use deskpane_iroh::{EndpointTicket, SecretKey};

    fn record(address: String, fingerprint: String) -> PairedHostRecord {
        PairedHostRecord {
            host_id: "host".into(),
            host_name: "Host".into(),
            address,
            port: 0,
            cert_fingerprint: fingerprint,
            auth_token: String::new(),
            clipboard_enabled: false,
            selected_display_id: None,
            client_id: None,
            wake_interfaces: Vec::new(),
            power_capable: None,
        }
    }

    #[test]
    fn announcements_add_addresses_for_the_same_key_only() {
        let (key, other) = (SecretKey::generate().public(), SecretKey::generate().public());
        let ticket = |id, ip: &str| {
            let addr = EndpointAddr::new(id)
                .with_ip_addr(ip.parse().unwrap())
                .with_relay_url("https://relay.example.invalid".parse().unwrap());
            EndpointTicket::new(addr).to_string()
        };
        let saved = EndpointAddr::new(key).with_ip_addr("192.168.1.2:39450".parse().unwrap());
        let saved = format!("{PREFIX}{}", EndpointTicket::new(saved));
        let routes = |hint: Option<String>, pin: String| {
            route(&Target { host: record(saved.clone(), pin), hint })
        };
        let moved = routes(Some(ticket(key, "192.168.1.9:40000")), key.to_string()).unwrap();
        assert_eq!(moved.ip_addrs().count(), 2);
        assert_eq!(moved.relay_urls().count(), 0);
        let same = routes(Some(ticket(other, "192.168.1.9:40000")), key.to_string()).unwrap();
        assert_eq!(same.ip_addrs().count(), 1);
        assert!(routes(None, other.to_string()).is_none());
    }
}
