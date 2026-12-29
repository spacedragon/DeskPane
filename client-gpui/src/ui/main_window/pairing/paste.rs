//! What users paste into the dialog instead of typing it.
use deskpane_code::{Code, Number};
use zeroize::Zeroizing;

/// The number and the code, from text that contains both or from a link for a
/// temporary visit.
pub(super) fn pasted_codes(text: &str) -> Option<(Number, Zeroizing<String>)> {
    let text = text.trim();
    if text.starts_with("https://") {
        let fragment = text.split_once('#')?.1;
        let value = |name| fragment.split('&').find_map(|part| part.strip_prefix(name));
        return Some((Number::canonical(value("id=")?).ok()?, code(value("key=")?)?));
    }
    // Labels in any language may stand before both.
    let words: Vec<_> = text
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '-')
        .filter(|word| !word.is_empty())
        .collect();
    let numeric = |word: &&str| word.bytes().all(|b| b.is_ascii_digit() || b == b'-');
    let start = words.iter().position(|word| numeric(&word))?;
    let mut number = String::new();
    let mut rest = words[start..].iter();
    while number.bytes().filter(u8::is_ascii_digit).count() < 9 {
        number += rest.next().filter(|word| numeric(word))?;
    }
    let number = Number::parse(&number).ok()?;
    let code = match rest.as_slice() {
        [.., a, b] if a.len() + b.len() == 6 => code(&[*a, *b].concat())?,
        [.., last] => code(last)?,
        [] => return None,
    };
    Some((number, code))
}

/// As the Host shows it.
fn code(text: &str) -> Option<Zeroizing<String>> {
    Code::parse(text).ok()?;
    let text = Zeroizing::new(text.replace('-', "").to_ascii_uppercase());
    Some(Zeroizing::new(format!("{}-{}", &text[..3], &text[3..])))
}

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
    use super::{pasted_codes, pasted_pairing};

    #[test]
    fn number_and_code_are_found_in_pasted_text_and_links() {
        for text in [
            "482 913 053 K7Q-2MX",
            "482913053 k7q2mx",
            "482-913-053 K7Q 2MX",
            "  短号 482 913 053  码 K7Q-2MX ",
            "Short number: 482 913 053, Code: K7Q-2MX",
            "https://deskpane.app/#id=482913053&key=K7Q2MX",
            "https://deskpane.app/#key=K7Q-2MX&id=482913053",
        ] {
            let (number, code) = pasted_codes(text).expect(text);
            assert_eq!((number.digits(), code.as_str()), ("482913053", "K7Q-2MX"), "{text}");
        }
        for text in [
            "",
            "482 913 053",
            "K7Q-2MX",
            // A wrong check digit, and the old six digits.
            "482 913 054 K7Q-2MX",
            "482 913 053 482 913",
            "https://deskpane.app/#id=482913053",
            "https://deskpane.app/?id=482913053&key=K7Q2MX",
            "123456 192.0.2.7:39450 SHA256 ab",
        ] {
            assert!(pasted_codes(text).is_none(), "{text}");
        }
    }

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
        for extended in [false, true] {
            use deskpane_host::local::{AccessPanel, Use};
            s.seconds = 30;
            s.access = extended.then(|| AccessPanel { purpose: Use::Legacy, ..Default::default() });
            s.addresses.lan = None;
            s.addresses.ticket = None;
            assert!(s.selected_copy(&s, false, false).is_none());
            assert_eq!(s.selected_copy(&s, false, true), s.code);
            s.addresses.lan = Some("  ".into());
            s.addresses.ticket = Some("\t".into());
            assert!(s.selected_copy(&s, false, false).is_none());
            assert_eq!(s.selected_copy(&s, false, true), s.code);
            s.addresses.lan = Some("192.0.2.7:39450".into());
            s.addresses.ticket = None;
            let copied = s.selected_copy(&s, false, false).unwrap();
            assert_eq!(pasted_pairing(&copied).unwrap().pin, s.fingerprint);
            s.addresses.lan = None;
            s.addresses.ticket = Some(ticket.clone());
            let copied = s.selected_copy(&s, false, false).unwrap();
            assert_eq!(pasted_pairing(&copied).unwrap().pin, id.to_string());
        }
        s.addresses.lan = Some("192.0.2.7:39450".into());
        s.addresses.ticket = Some("broken".into());
        assert!(pasted_pairing(&s.pairing_info()).is_none());
    }
}
