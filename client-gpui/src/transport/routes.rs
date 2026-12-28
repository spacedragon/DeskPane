//! Only a connection that the pinned key protects may teach us new persistent
//! routes: after a Welcome, or for a relay as soon as the Host answers over it.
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

/// Every relay is asked at each connection, so only the last ones that
/// answered are kept.
const RELAYS: usize = 3;
/// Next to the address in the saved list, newest first. Older versions of the
/// app and other clients ignore it.
const RECENT: &str = "recentRelays";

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

    /// The paired Host has answered over this relay. It is recorded as the
    /// newest one even if the address contains it already.
    pub fn over_relay(record: &PairedHostRecord, relay: RelayUrl) -> Option<Self> {
        let old = parse_ticket(record.address.strip_prefix(PREFIX)?).ok()?;
        Self::same_host(record, EndpointAddr::new(old.id).with_relay_url(relay))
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
        Self::same_host(record, fresh).filter(|new| new.address(&record.address, &[]).is_some())
    }

    fn same_host(record: &PairedHostRecord, fresh: EndpointAddr) -> Option<Self> {
        (record.host_id == device_id(fresh.id) && record.cert_fingerprint == fresh.id.to_string())
            .then(|| Self { original: record.clone(), fresh })
    }

    pub fn host_id(&self) -> &str {
        &self.original.host_id
    }

    /// The relays to keep of this address, newest first. `recent` is what was
    /// recorded before, and it may know less than the address.
    fn relays(&self, old: &EndpointAddr, recent: &[RelayUrl]) -> Vec<RelayUrl> {
        let mut relays: Vec<_> = self.fresh.relay_urls().cloned().collect();
        let known = recent.iter().filter(|url| old.relay_urls().any(|known| known == *url));
        for url in known.chain(old.relay_urls()) {
            if !relays.contains(url) {
                relays.push(url.clone());
            }
        }
        relays.truncate(RELAYS);
        relays
    }

    /// The saved address with the new routes, or `None` if it has them all.
    /// Another connection may have added a route since this one began.
    fn address(&self, saved: &str, recent: &[RelayUrl]) -> Option<String> {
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
        let relays = self.relays(&old, recent);
        next.addrs.retain(|a| !matches!(a, TransportAddr::Relay(url) if !relays.contains(url)));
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
        let recent: Vec<RelayUrl> = host[RECENT]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|url| url.as_str()?.parse().ok())
            .collect();
        let Some(old) = saved.address.strip_prefix(PREFIX).and_then(|t| parse_ticket(t).ok()) else {
            return Ok(false);
        };
        let relays = self.relays(&old, &recent);
        let address = self.address(&saved.address, &recent);
        if address.is_none() && (relays.len() < 2 || relays == recent) {
            return Ok(false);
        }
        let address = address.unwrap_or(saved.address);
        host["address"] = address.clone().into();
        // The order matters only between several.
        if relays.len() > 1 {
            host[RECENT] = relays.iter().map(RelayUrl::to_string).collect::<Vec<_>>().into();
        }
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
            client_id: None,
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
        let addr = routes(&update.address(&paired.address, &[]).unwrap());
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
        let other = PairingStore::new(pairs.path().to_owned());
        let held = other.lock().unwrap();
        assert!(matches!(
            update.apply(&pairs, &mut paired),
            Err(err) if err.kind() == io::ErrorKind::WouldBlock
        ));
        assert!(paired.address == update.original.address);
        drop(held);
        // Neither of two connections undoes what the other one learned.
        assert!(moved.apply(&pairs, &mut paired).unwrap());
        assert!(!moved.apply(&pairs, &mut paired).unwrap());
        assert!(update.apply(&pairs, &mut paired).unwrap());
        assert!(routes(&paired.address).relay_urls().any(|url| *url == named));
        assert_eq!(routes(&paired.address).relay_urls().count(), 3);
        json["hosts"][0]["address"] = paired.address.clone().into();
        let recent = |relays: [&str; 3]| -> serde_json::Value {
            relays.map(|name| format!("https://{name}.example.org/")).to_vec().into()
        };
        json["hosts"][0][RECENT] = recent(["trusted", "named", "prior"]);
        let saved = || -> serde_json::Value {
            serde_json::from_slice(&fs::read(pairs.path()).unwrap()).unwrap()
        };
        assert_eq!(saved(), json);

        // Only the last relays that answered are kept, whatever their names.
        let answer = |paired: &mut PairedHostRecord, name: &str| {
            let relay = format!("https://{name}.example.org").parse().unwrap();
            RouteRefresh::over_relay(paired, relay).unwrap().apply(&pairs, paired).unwrap()
        };
        assert!(answer(&mut paired, "prior") && !answer(&mut paired, "prior"));
        assert_eq!(saved()["hosts"][0][RECENT], recent(["prior", "trusted", "named"]));
        assert_eq!(saved()["hosts"][0]["address"], json["hosts"][0]["address"]);
        let shown = pairs.load();
        assert!(answer(&mut paired, "zone"));
        assert_eq!(saved()["hosts"][0][RECENT], recent(["zone", "prior", "trusted"]));
        assert_eq!(routes(&paired.address).relay_urls().count(), 3);
        assert_eq!(routes(&paired.address).ip_addrs().count(), 2);
        assert!(!routes(&paired.address).relay_urls().any(|url| *url == named));
        assert_eq!(saved()["hosts"][0]["futureField"], true);
        // A change of the user counts although the list has a new route by now.
        let named = pairs.rename_host(&paired.host_id, "Office", &shown).unwrap();
        assert_eq!(named.hosts[0].address, paired.address);
        let mut delayed = update.original.clone();
        pairs.remove_host(&delayed.host_id, &pairs.load()).unwrap();
        assert!(!update.apply(&pairs, &mut delayed).unwrap());
        assert!(pairs.load().hosts.is_empty());
    }
}
