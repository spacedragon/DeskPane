//! What the user pastes. Errors are codes for the page, never the pasted text.
use deskpane_protocol::session_key::{Secret, SessionKey};
use iroh::{EndpointAddr, EndpointId, RelayUrl, TransportAddr};

pub struct Key {
    /// Only leads through the relay. A browser cannot open UDP sockets.
    pub host: EndpointAddr,
    pub relay: RelayUrl,
    pub secret: Option<Secret>,
}

pub fn parse(text: &str) -> Result<Key, &'static str> {
    let text = text.trim();
    if text.is_empty() {
        return Err("empty");
    }
    let Some(key) = SessionKey::parse(text) else {
        // Codes for other DeskPane applications, which pair for good.
        let first = text.split_whitespace().next().unwrap_or_default();
        let six = first.len() == 6 && first.bytes().all(|b| b.is_ascii_digit());
        return Err(if six || first.starts_with("endpoint") { "pairing_info" } else { "invalid_key" });
    };
    let id = EndpointId::from_bytes(&key.host).map_err(|_| "invalid_key")?;
    route(id, &key.relay, Some(key.secret))
}

pub fn route(id: EndpointId, address: &str, secret: Option<Secret>) -> Result<Key, &'static str> {
    let relay: RelayUrl = address.parse().map_err(|_| "invalid_key")?;
    let mut url = (*relay).clone();
    let trusted = matches!(url.scheme(), "https" | "http")
        && url.username().is_empty()
        && url.password().is_none()
        && url.query().is_none()
        && url.fragment().is_none();
    // Default relays are named with the final dot of a complete DNS name. Safari
    // finds no certificate for that spelling, although it is the same server.
    let host = url.host_str().unwrap_or_default().trim_end_matches('.').to_owned();
    if !trusted || host.is_empty() || url.set_host(Some(&host)).is_err() {
        return Err("invalid_key");
    }
    let relay = RelayUrl::from(url);
    let host = EndpointAddr::from_parts(id, [TransportAddr::Relay(relay.clone())]);
    Ok(Key { host, relay, secret })
}

#[cfg(test)]
mod tests {
    use super::*;
    use iroh::SecretKey;

    fn text(relay: &str) -> (String, EndpointId) {
        let id = SecretKey::generate().public();
        let key = SessionKey { host: *id.as_bytes(), relay: relay.into(), secret: Secret::new([3; 16]) };
        (key.to_text().unwrap(), id)
    }

    #[test]
    fn a_key_leads_to_the_host_through_its_relay_only() {
        let (key, id) = text("https://relay.example.org./");
        let key = parse(&format!(" {key}\n")).ok().unwrap();
        assert_eq!(key.host.id, id);
        assert_eq!(key.relay.to_string(), "https://relay.example.org/");
        assert_eq!(key.host.addrs.len(), 1);
        assert!(key.secret.unwrap().matches(&Secret::new([3; 16])));
    }

    #[test]
    fn unusable_input_names_the_reason_without_repeating_it() {
        for (text, reason) in [
            (" \n".into(), "empty"),
            ("hello".into(), "invalid_key"),
            ("endpointabc".into(), "pairing_info"),
            ("123456\r\n192.0.2.7:39450".into(), "pairing_info"),
            (text("https://name:pass@relay.example.org/").0, "invalid_key"),
            (text("ftp://relay.example.org/").0, "invalid_key"),
            (text("").0, "invalid_key"),
        ] {
            assert_eq!(parse(&text).err(), Some(reason), "{text:?}");
        }
    }
}
