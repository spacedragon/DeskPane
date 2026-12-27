//! The one text a Host shows for a temporary session. It carries the way to the
//! Host and a random secret that the Host accepts once, so the other side needs
//! no address, device ID or lasting pairing.
use std::fmt;

use data_encoding::BASE32_NOPAD;

/// Marks the text, so that nothing takes it for ordinary copied text.
pub const PREFIX: &str = "deskpanekey";
/// Precedes the secret where a pairing code is expected.
pub const REDEEM_PREFIX: &str = "session:";
/// QUIC application code of a client that ends its session for good. Any other
/// end is taken for a lost connection, after which it may come back.
pub const END_CODE: u32 = 0x20;
const VERSION: u8 = 1;
const MAX_TEXT: usize = 1024;

#[derive(Clone, PartialEq, Eq)]
pub struct Secret([u8; 16]);

/// Never prints the secret, not even into a log at trace level.
impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(..)")
    }
}

impl Secret {
    /// `bytes` must come from a cryptographic random generator.
    pub fn new(bytes: [u8; 16]) -> Self {
        Self(bytes)
    }

    /// What a client sends as `pairing_code`.
    pub fn redeem_code(&self) -> String {
        format!("{REDEEM_PREFIX}{}", encode(&self.0))
    }

    pub fn from_redeem_code(code: &str) -> Option<Self> {
        decode(code.strip_prefix(REDEEM_PREFIX)?)?.try_into().ok().map(Self)
    }

    /// Takes the same time wherever the two differ.
    pub fn matches(&self, other: &Self) -> bool {
        self.0.iter().zip(&other.0).fold(0, |diff, (a, b)| diff | (a ^ b)) == 0
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionKey {
    /// The public key that the Host has to prove.
    pub host: [u8; 32],
    pub relay: String,
    pub secret: Secret,
}

fn encode(bytes: &[u8]) -> String {
    BASE32_NOPAD.encode(bytes).to_ascii_lowercase()
}

fn decode(text: &str) -> Option<Vec<u8>> {
    BASE32_NOPAD.decode(text.to_ascii_uppercase().as_bytes()).ok()
}

impl SessionKey {
    /// `None` if the relay address is too long for a key.
    pub fn to_text(&self) -> Option<String> {
        let mut bytes = vec![VERSION];
        bytes.extend(self.host);
        bytes.push(self.relay.len().try_into().ok()?);
        bytes.extend(self.relay.as_bytes());
        bytes.extend(self.secret.0);
        Some(format!("{PREFIX}{}", encode(&bytes)))
    }

    /// Rejects a key of which a part is missing. Line breaks from a message in
    /// between do not matter.
    pub fn parse(text: &str) -> Option<Self> {
        if text.len() > MAX_TEXT {
            return None;
        }
        let text: String = text.split_whitespace().collect();
        let bytes = decode(text.strip_prefix(PREFIX)?)?;
        let (&version, rest) = bytes.split_first()?;
        let (host, rest) = rest.split_first_chunk::<32>()?;
        let (&length, rest) = rest.split_first()?;
        let (relay, secret) = rest.split_at_checked(length.into())?;
        if version != VERSION {
            return None;
        }
        Some(Self {
            host: *host,
            relay: String::from_utf8(relay.to_vec()).ok()?,
            secret: Secret(secret.try_into().ok()?),
        })
    }
}

/// Whether copied text holds a key. Clipboards are not shared then.
pub fn is_session_key(text: &str) -> bool {
    let text = text.trim_start();
    text.get(..PREFIX.len()).is_some_and(|start| start == PREFIX)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key() -> SessionKey {
        SessionKey {
            host: [7; 32],
            relay: "https://relay.example.org./".into(),
            secret: Secret::new(*b"0123456789abcdef"),
        }
    }

    #[test]
    fn a_key_survives_the_way_through_a_message() {
        let text = key().to_text().unwrap();
        assert!(text.bytes().all(|b| b.is_ascii_alphanumeric()), "one double click selects it");
        assert_eq!(SessionKey::parse(&text), Some(key()));
        let (a, b) = text.split_at(60);
        assert_eq!(SessionKey::parse(&format!("  {a}\r\n{b}\n")), Some(key()));
        assert!(is_session_key(&format!("\n{text}")));
        assert!(!is_session_key("deskpane"));
    }

    #[test]
    fn damaged_keys_are_rejected() {
        let text = key().to_text().unwrap();
        for end in 0..text.len() {
            assert_eq!(SessionKey::parse(&text[..end]), None, "{end}");
        }
        assert_eq!(SessionKey::parse(&format!("{text}aa")), None);
        assert_eq!(SessionKey::parse(&text[1..]), None);
        assert_eq!(SessionKey::parse(&"a".repeat(MAX_TEXT + 1)), None);
        assert_eq!(SessionKey { relay: "r".repeat(256), ..key() }.to_text(), None);
    }

    #[test]
    fn the_secret_is_never_printed_and_never_a_pairing_code() {
        let key = key();
        assert!(format!("{key:?}").contains("Secret(..)"));
        let code = key.secret.redeem_code();
        let back = Secret::from_redeem_code(&code).unwrap();
        assert!(back.matches(&key.secret));
        assert!(!back.matches(&Secret::new([0; 16])));
        for code in ["482913", "session:", "session:aa", &code[..code.len() - 1]] {
            assert_eq!(Secret::from_redeem_code(code), None);
        }
    }
}
