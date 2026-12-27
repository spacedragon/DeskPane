//! What the user pastes to add a Host. Errors are codes for the page, never the
//! pasted text, which can contain a pairing code.
use iroh::{EndpointAddr, RelayUrl, TransportAddr};
use iroh_tickets::endpoint::EndpointTicket;

#[derive(Debug, PartialEq, Eq)]
pub struct Pasted {
    pub ticket: String,
    pub endpoint_id: String,
    pub relay: String,
    /// Only the complete pairing info of a Host contains the code.
    pub code: Option<String>,
}

fn is_code(text: &str) -> bool {
    text.len() == 6 && text.bytes().all(|b| b.is_ascii_digit())
}

/// A browser cannot open UDP sockets, so only the relay of the ticket counts.
pub fn relay_route(ticket: &str) -> Result<(EndpointAddr, RelayUrl), &'static str> {
    if ticket.len() > 8192 {
        return Err("invalid_ticket");
    }
    let ticket: EndpointTicket = ticket.trim().parse().map_err(|_| "invalid_ticket")?;
    let addr = ticket.endpoint_addr();
    let relay = addr.relay_urls().next().ok_or("no_relay")?.clone();
    let trusted = matches!(relay.scheme(), "https" | "http")
        && relay.host().is_some()
        && relay.username().is_empty()
        && relay.password().is_none()
        && relay.query().is_none()
        && relay.fragment().is_none();
    if !trusted {
        return Err("invalid_ticket");
    }
    // Default relays are named with the final dot of a complete DNS name. Safari
    // finds no certificate for that spelling, although it is the same server.
    let mut url = (*relay).clone();
    let host = url.host_str().unwrap_or_default().trim_end_matches('.').to_owned();
    url.set_host(Some(&host)).map_err(|_| "invalid_ticket")?;
    let relay = RelayUrl::from(url);
    let route = EndpointAddr::from_parts(addr.id, [TransportAddr::Relay(relay.clone())]);
    Ok((route, relay))
}

/// Accepts a connection code or the whole block of **Copy pairing info**: the
/// code, an optional LAN address, the ticket and the certificate fingerprint.
pub fn parse(text: &str) -> Result<Pasted, &'static str> {
    let fields: Vec<_> = text.split_whitespace().take(7).collect();
    let (code, ticket) = match fields.as_slice() {
        [] => return Err("empty"),
        [ticket] => (None, *ticket),
        [code, routes @ .., "SHA256", _] if is_code(code) => {
            let ticket = routes.iter().find(|r| r.parse::<std::net::SocketAddr>().is_err());
            (Some(code.to_string()), *ticket.ok_or("no_relay")?)
        }
        _ => return Err("invalid_ticket"),
    };
    // The address form that native clients accept needs a TCP connection.
    if ticket.parse::<std::net::SocketAddr>().is_ok() || ticket.parse::<std::net::IpAddr>().is_ok() {
        return Err("address_only");
    }
    let (addr, relay) = relay_route(ticket)?;
    Ok(Pasted {
        ticket: ticket.to_owned(),
        endpoint_id: addr.id.to_string(),
        relay: relay.to_string(),
        code,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use iroh::SecretKey;

    fn ticket(relay: Option<&str>) -> (String, String) {
        let id = SecretKey::generate().public();
        let mut addr = EndpointAddr::new(id).with_ip_addr("192.0.2.7:39450".parse().unwrap());
        if let Some(url) = relay {
            addr = addr.with_relay_url(url.parse().unwrap());
        }
        (EndpointTicket::new(addr).to_string(), id.to_string())
    }

    #[test]
    fn the_whole_pairing_info_and_a_bare_ticket_are_accepted() {
        let (t, id) = ticket(Some("https://relay.example.org./"));
        let pin = "ab".repeat(32);
        for lan in ["", "192.0.2.7:39450\r\n"] {
            let got = parse(&format!("123456\r\n{lan}{t}\r\nSHA256 {pin}")).unwrap();
            assert_eq!((got.code.as_deref(), &got.ticket, &got.endpoint_id), (Some("123456"), &t, &id));
            assert_eq!(got.relay, "https://relay.example.org/");
        }
        assert_eq!(parse(&format!("  {t}\n")).unwrap().code, None);
    }

    #[test]
    fn unusable_input_names_the_reason_without_repeating_it() {
        let pin = "ab".repeat(32);
        let (direct_only, _) = ticket(None);
        let (with_password, _) = ticket(Some("https://name:pass@relay.example.org/"));
        for (text, reason) in [
            (" \n".into(), "empty"),
            ("endpointabc".into(), "invalid_ticket"),
            ("192.0.2.7:39450".into(), "address_only"),
            ("192.0.2.7".into(), "address_only"),
            (format!("123456 192.0.2.7:39450 SHA256 {pin}"), "no_relay"),
            (format!("12345x {direct_only} SHA256 {pin}"), "invalid_ticket"),
            (direct_only, "no_relay"),
            (with_password, "invalid_ticket"),
        ] {
            assert_eq!(parse(&text), Err(reason), "{text:?}");
        }
    }

    #[test]
    fn only_the_relay_is_dialed() {
        let (t, id) = ticket(Some("https://relay.example.org/"));
        let (addr, _) = relay_route(&t).unwrap();
        assert_eq!(addr.id.to_string(), id);
        assert_eq!(addr.ip_addrs().count(), 0);
    }
}
