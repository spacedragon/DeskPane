pub(super) struct PastedPairing {
    pub(super) address: String,
    pub(super) port: u16,
    pub(super) pin: String,
    pub(super) code: String,
}

/// A single-line input converts pasted line breaks to spaces. Only accept
/// the Host's complete format and never fall back from a bad ticket to IP.
pub(super) fn pasted_pairing(text: &str) -> Option<PastedPairing> {
    let fields: Vec<_> = text.split_whitespace().take(6).collect();
    let [code, routes @ .., "SHA256", fingerprint] = fields.as_slice() else {
        return None;
    };
    if code.len() != 6
        || !code.bytes().all(|b| b.is_ascii_digit())
        || fingerprint.len() != 64
        || !fingerprint.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return None;
    }
    let ticket = match routes {
        [route] => {
            if let Ok(addr) = route.parse::<std::net::SocketAddr>() {
                return Some(PastedPairing {
                    address: addr.ip().to_string(),
                    port: addr.port(),
                    pin: fingerprint.to_string(),
                    code: code.to_string(),
                });
            }
            route
        }
        [lan, ticket] if lan.parse::<std::net::SocketAddr>().is_ok() => ticket,
        _ => return None,
    };
    let peer = deskpane_iroh::parse_ticket(ticket).ok()?;
    Some(PastedPairing {
        address: format!("iroh:{ticket}"),
        port: 0,
        pin: peer.id.to_string(),
        code: code.to_string(),
    })
}

#[cfg(test)]
mod pairing_tests {
    use super::pasted_pairing;

    #[test]
    fn pasted_pairing_info_pins_the_ticket_or_certificate_without_retyping() {
        use deskpane_host::local::Snapshot;
        use deskpane_iroh::{EndpointAddr, EndpointTicket, SecretKey};
        let id = SecretKey::generate().public();
        let addr = EndpointAddr::new(id).with_ip_addr("127.0.0.1:39450".parse().unwrap());
        let mut s = Snapshot {
            code: Some("123456".into()),
            fingerprint: "ab".repeat(32),
            ..Default::default()
        };
        s.addresses.lan = deskpane_iroh::lan_address("192.0.2.7:39450".parse().unwrap());
        let tls = pasted_pairing(&s.pairing_info().replace("\r\n", " ")).unwrap();
        assert_eq!(tls.address, "192.0.2.7");
        assert_eq!(tls.port, 39450);
        assert_eq!(tls.pin, s.fingerprint);
        assert_eq!(tls.code, "123456");
        assert!(pasted_pairing("123456 192.0.2.7:39450 SHA256 ab").is_none());
        let ticket = EndpointTicket::new(addr).to_string();
        s.addresses.ticket = Some(ticket.clone());
        let quic = pasted_pairing(&s.pairing_info()).unwrap();
        assert_eq!(quic.pin, id.to_string());
        assert_eq!(quic.address, format!("iroh:{ticket}"));
        s.addresses.ticket = Some("broken".into());
        assert!(pasted_pairing(&s.pairing_info()).is_none());
    }
}
