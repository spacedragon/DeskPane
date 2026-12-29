//! Only a connection that the pinned key protects may teach us new persistent
//! routes, and only after a Welcome. A relay must also carry that connection.
use std::{
    fs,
    io::{self, Write},
    net::SocketAddr,
};

use crate::model::store::{PairedHostRecord, PairingStore};
use deskpane_iroh::{
    Connection, EndpointAddr, EndpointTicket, PREFIX, RelayUrl, device_id,
    iroh::TransportAddr,
    parse_ticket, public_routes,
};

#[derive(Clone)]
pub struct RouteRefresh {
    original: PairedHostRecord,
    fresh: EndpointAddr,
}

impl std::fmt::Debug for RouteRefresh {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("RouteRefresh")
    }
}

impl RouteRefresh {
    #[cfg(all(test, deskpane_isolated_tests, target_os = "macos"))]
    pub(crate) fn changed_loopback_route(record: &PairedHostRecord, port: u16) -> Self {
        Self::merge(record, Some(([127, 0, 0, 1], port).into()), None).unwrap()
    }

    pub(super) fn after_welcome(
        record: &PairedHostRecord,
        conn: &Connection,
        ticket: Option<&str>,
    ) -> Option<Self> {
        if record.host_id != device_id(conn.remote_id()) {
            return None;
        }
        let direct = conn
            .paths()
            .iter()
            .find_map(|p| match p.remote_addr() {
                TransportAddr::Ip(sa) if p.is_selected() => Some(*sa),
                _ => None,
            });
        Self::merge(record, direct, ticket)
    }

    /// The paired Host has accepted a session over this relay.
    pub fn over_relay(record: &PairedHostRecord, relay: RelayUrl) -> Option<Self> {
        let old = parse_ticket(record.address.strip_prefix(PREFIX)?).ok()?;
        Self::refresh(record, EndpointAddr::new(old.id).with_relay_url(relay))
    }

    fn merge(
        record: &PairedHostRecord,
        direct: Option<SocketAddr>,
        ticket: Option<&str>,
    ) -> Option<Self> {
        let old = parse_ticket(record.address.strip_prefix(PREFIX)?).ok()?;
        // The authenticated Host may supply its actual relay even when first paired on LAN.
        // A missing/invalid extension (including pre-upgrade hosts) is harmless.
        let mut next = ticket
            .and_then(|s| parse_ticket(s).ok())
            .filter(|a| a.id == old.id)
            .map(public_routes)
            .unwrap_or_else(|| EndpointAddr::new(old.id));
        if let Some(sa) = direct {
            // Interface indices are local to a machine and can change on wake.
            if !matches!(sa, SocketAddr::V6(v) if v.ip().is_unicast_link_local()) {
                next.addrs.insert(TransportAddr::Ip(sa));
            }
        }
        Self::refresh(record, next)
    }

    fn refresh(record: &PairedHostRecord, fresh: EndpointAddr) -> Option<Self> {
        if record.host_id != device_id(fresh.id) || record.cert_fingerprint != fresh.id.to_string() {
            return None;
        }
        let refresh = Self { original: record.clone(), fresh };
        refresh.address(&record.address).map(|_| refresh)
    }

    /// The saved address with the new routes, or `None` if it has them all.
    /// Another connection may have added a route since this one began.
    fn address(&self, saved: &str) -> Option<String> {
        let old = parse_ticket(saved.strip_prefix(PREFIX)?).ok()?;
        if old.id != self.fresh.id {
            return None;
        }
        let mut next = self.fresh.clone();
        // Supersede stale ports for the same IP, retaining other manual/VPN and trusted relay paths.
        let fresh: std::collections::BTreeSet<_> = next.ip_addrs().map(|sa| sa.ip()).collect();
        next.addrs.extend(
            old.addrs
                .iter()
                .filter(|a| !matches!(a, TransportAddr::Ip(sa) if fresh.contains(&sa.ip())))
                .cloned(),
        );
        if next == old {
            return None;
        }
        let ticket = EndpointTicket::new(next).to_string();
        parse_ticket(&ticket).ok()?;
        Some(format!("{PREFIX}{ticket}"))
    }

    /// Apply only to the same pairing that initiated the dial. Preserve unknown Swift fields,
    /// changes to display/clipboard preferences, and file permissions.
    pub fn apply(&self, store: &PairingStore, current: &mut PairedHostRecord) -> io::Result<bool> {
        let matches = |h: &PairedHostRecord| {
            h.host_id == self.original.host_id
                && h.cert_fingerprint == self.original.cert_fingerprint
                && h.auth_token == self.original.auth_token
        };
        if !matches(current) {
            return Ok(false);
        }
        let Some(address) = self.address(&current.address) else {
            return Ok(false);
        };
        let _lock = store.lock()?;
        let path = store.path();
        let meta = path.symlink_metadata()?;
        if !meta.is_file() {
            return Ok(false);
        }
        let bytes = fs::read(path)?;
        let mut json: serde_json::Value = serde_json::from_slice(&bytes)?;
        let Some(hosts) = json["hosts"].as_array_mut() else {
            return Ok(false);
        };
        let mut matching = hosts.iter_mut().filter(|h| h["hostId"] == current.host_id);
        let Some(host) = matching.next() else {
            return Ok(false);
        };
        if matching.next().is_some() {
            return Ok(false);
        }
        let mut saved: PairedHostRecord = serde_json::from_value(host.clone())?;
        saved.cert_fingerprint =
            crate::model::store::normalize_fingerprint(&saved.cert_fingerprint);
        if !matches(&saved) || saved.address != current.address {
            return Ok(false);
        }
        host["address"] = address.clone().into();
        let mut tmp =
            tempfile::NamedTempFile::new_in(path.parent().unwrap_or(std::path::Path::new(".")))?;
        tmp.write_all(&serde_json::to_vec_pretty(&json)?)?;
        tmp.as_file().set_permissions(meta.permissions())?;
        tmp.as_file().sync_all()?;
        if fs::read(path)? != bytes {
            return Ok(false);
        }
        tmp.persist(path).map_err(|e| e.error)?;
        current.address = address;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use deskpane_iroh::SecretKey;

    #[test]
    fn authenticated_refresh_preserves_fallback_and_rejects_stale_pairing() {
        let id = SecretKey::generate().public();
        let old = EndpointAddr::new(id)
            .with_ip_addr("192.168.1.2:56962".parse().unwrap())
            .with_ip_addr("100.90.1.1:39450".parse().unwrap())
            .with_relay_url("https://prior.example.org".parse().unwrap());
        let mut paired = PairedHostRecord {
            address: format!("iroh:{}", EndpointTicket::new(old)),
            port: 0,
            host_name: "Test".into(),
            host_id: device_id(id),
            cert_fingerprint: id.to_string(),
            auth_token: "fixture".into(),
            selected_display_id: None,
            clipboard_enabled: false,
        };
        let fresh = |id| {
            EndpointTicket::new(
                EndpointAddr::new(id)
                    .with_relay_url("https://trusted.example.org".parse().unwrap()),
            )
            .to_string()
        };
        assert!(
            RouteRefresh::merge(&paired, None, Some(&fresh(SecretKey::generate().public())))
                .is_none()
        );
        let update = RouteRefresh::merge(
            &paired,
            Some("192.168.1.2:39450".parse().unwrap()),
            Some(&fresh(id)),
        )
        .unwrap();
        let routes = |address: &str| parse_ticket(address.strip_prefix(PREFIX).unwrap()).unwrap();
        let addr = routes(&update.address(&paired.address).unwrap());
        assert_eq!(addr.relay_urls().count(), 2);
        assert_eq!(addr.ip_addrs().count(), 2);
        assert!(addr.ip_addrs().all(|a| a.port() == 39450));
        // A relay from the directory is saved as soon as the Host answers there.
        let named: RelayUrl = "https://named.example.org".parse().unwrap();
        let moved = RouteRefresh::over_relay(&paired, named.clone()).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let pairs = PairingStore::new(dir.path().join("pairs.json"));
        let mut changed = paired.clone();
        changed.auth_token = "different".into();
        pairs.upsert_host(changed, &pairs.load()).unwrap();
        assert!(!update.apply(&pairs, &mut paired).unwrap());
        pairs.upsert_host(paired.clone(), &pairs.load()).unwrap();
        let mut json: serde_json::Value =
            serde_json::from_slice(&fs::read(pairs.path()).unwrap()).unwrap();
        json["hosts"][0]["futureField"] = true.into();
        fs::write(pairs.path(), serde_json::to_vec(&json).unwrap()).unwrap();
        let held = pairs.lock().unwrap();
        assert!(matches!(
            update.apply(&pairs, &mut paired),
            Err(err) if err.kind() == io::ErrorKind::WouldBlock
        ));
        assert!(paired.address == update.original.address);
        drop(held);
        // Neither of two connections undoes what the other one learned.
        assert!(moved.apply(&pairs, &mut paired).unwrap());
        assert!(RouteRefresh::over_relay(&paired, named.clone()).is_none());
        assert!(!moved.apply(&pairs, &mut paired).unwrap());
        assert!(update.apply(&pairs, &mut paired).unwrap());
        assert!(routes(&paired.address).relay_urls().any(|url| *url == named));
        assert_eq!(routes(&paired.address).relay_urls().count(), 3);
        json["hosts"][0]["address"] = paired.address.into();
        assert!(
            serde_json::from_slice::<serde_json::Value>(&fs::read(pairs.path()).unwrap()).unwrap()
                == json
        );
        let mut delayed = update.original.clone();
        pairs.remove_host(&delayed.host_id, &pairs.load()).unwrap();
        assert!(!update.apply(&pairs, &mut delayed).unwrap());
        assert!(pairs.load().hosts.is_empty());
    }
}
