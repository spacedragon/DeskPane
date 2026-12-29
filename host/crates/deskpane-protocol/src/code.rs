//! Separate framing for the proposed code stream. No control-stream dispatch.
use base64::{engine::general_purpose::URL_SAFE_NO_PAD as B64, Engine};
use serde::{de::Error, Deserialize, Deserializer, Serialize, Serializer};
use zeroize::{Zeroize, Zeroizing};

pub const MAX_PAYLOAD: usize = 2048;
#[derive(Debug, PartialEq, Eq)]
pub struct Invalid;

pub struct Bytes<const N: usize>(pub [u8; N]);
impl<const N: usize> Drop for Bytes<N> {
    fn drop(&mut self) {
        self.0.zeroize()
    }
}
impl<const N: usize> Serialize for Bytes<N> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&Zeroizing::new(B64.encode(self.0.as_slice())))
    }
}
impl<'de, const N: usize> Deserialize<'de> for Bytes<N> {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let encoded = <&str>::deserialize(d)?;
        let mut bytes = Self([0; N]);
        if B64.decode_slice(encoded, &mut bytes.0) != Ok(N) {
            return Err(D::Error::custom("invalid bytes"));
        }
        Ok(bytes)
    }
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Entry {
    Number(String),
    Pass(Bytes<32>),
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Device {
    pub key: Bytes<32>,
    pub signature: Bytes<64>,
}

#[derive(Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
#[derive(Debug, Default)]
pub enum Kind {
    Browser,
    #[default]
    App,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reason {
    Refused,
    Busy,
    CodeUsed,
    RetryUnknown,
    /// Only over TLS: a temporary code needs a desktop, and that needs QUIC.
    DirectRequired,
}

/// The token is opaque text in the control protocol.
#[derive(Serialize, Deserialize)]
pub struct Token(pub String);
impl Drop for Token {
    fn drop(&mut self) {
        self.0.zeroize()
    }
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Message {
    CodeStart {
        version: u16,
        #[serde(skip_serializing_if = "Option::is_none")]
        entry: Option<Entry>,
        attempt: Bytes<16>,
        retry: bool,
        ke1: Bytes<96>,
    },
    CodeReply {
        ke2: Bytes<320>,
    },
    CodeFinish {
        ke3: Bytes<64>,
        name: String,
        kind: Kind,
        #[serde(skip_serializing_if = "Option::is_none")]
        device: Option<Device>,
    },
    CodeResult {
        host_id: String,
        host_name: String,
        token: Token,
    },
    CodeError {
        reason: Reason,
    },
}

// Serde accepts structs as positional arrays and Option fields as null.
// Check the JSON shape first without retaining a second copy of any secrets.
// The typed pass below checks member names, required fields and values.
struct Shape;
impl<'de> Deserialize<'de> for Shape {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        d.deserialize_any(Shape)
    }
}
impl<'de> serde::de::Visitor<'de> for Shape {
    type Value = Self;
    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("object, string, boolean or unsigned integer")
    }
    fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<Self, A::Error> {
        while map.next_entry::<serde::de::IgnoredAny, Shape>()?.is_some() {}
        Ok(self)
    }
    fn visit_str<E: Error>(self, _: &str) -> Result<Self, E> {
        Ok(self)
    }
    fn visit_bool<E: Error>(self, _: bool) -> Result<Self, E> {
        Ok(self)
    }
    fn visit_u64<E: Error>(self, _: u64) -> Result<Self, E> {
        Ok(self)
    }
}

fn forbidden(c: char) -> bool {
    c.is_control()
        || matches!(c, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

fn visible_name(s: &str) -> bool {
    use icu_properties::{
        props::{DefaultIgnorableCodePoint, GeneralCategory, GeneralCategoryGroup as Group},
        CodePointMapData, CodePointSetData,
    };
    let categories = CodePointMapData::<GeneralCategory>::new();
    let ignored = CodePointSetData::new::<DefaultIgnorableCodePoint>();
    s.chars().any(|c| {
        c != '\u{2800}'
            && !ignored.contains(c)
            && [
                Group::Letter,
                Group::Number,
                Group::Punctuation,
                Group::Symbol,
            ]
            .iter()
            .any(|g| g.contains(categories.get(c)))
    })
}

/// Prepare a local client or host name before constructing the wire message.
/// Incoming frames are validated strictly and never silently repaired.
pub fn clean_name(input: &str) -> String {
    let mut name = String::new();
    for c in input.chars().filter(|c| !forbidden(*c)) {
        if name.len() + c.len_utf8() > 128 {
            break;
        }
        name.push(c);
    }
    if !visible_name(&name) {
        "DeskPane".into()
    } else {
        name
    }
}

impl Message {
    fn validate(&self) -> Result<(), Invalid> {
        fn text(s: &str, max: usize) -> bool {
            !s.trim().is_empty() && s.len() <= max && !s.chars().any(forbidden)
        }
        let valid = match self {
            Self::CodeStart { version, entry, .. } => {
                *version == 1
                    && match entry {
                        Some(Entry::Number(n)) => {
                            n.len() == 9
                                && !n.starts_with('0')
                                && n.bytes().all(|b| b.is_ascii_digit())
                        }
                        _ => true,
                    }
            }
            Self::CodeFinish {
                name, kind, device, ..
            } => text(name, 128) && visible_name(name) && (*kind == Kind::App || device.is_none()),
            Self::CodeResult {
                host_id,
                host_name,
                token,
            } => {
                text(host_id, 128)
                    && text(host_name, 128)
                    && visible_name(host_name)
                    && text(&token.0, 512)
            }
            _ => true,
        };
        valid.then_some(()).ok_or(Invalid)
    }

    pub fn frame(&self) -> Result<Zeroizing<Vec<u8>>, Invalid> {
        self.validate()?;
        let mut frame = Zeroizing::new(Vec::with_capacity(4 + MAX_PAYLOAD));
        frame.extend([0; 4]);
        serde_json::to_writer(&mut *frame, self).map_err(|_| Invalid)?;
        let len = frame.len() - 4;
        if len > MAX_PAYLOAD {
            return Err(Invalid);
        }
        frame[..4].copy_from_slice(&(len as u32).to_be_bytes());
        Ok(frame)
    }

    /// Check the advertised limit before allocating a receive buffer as well.
    pub fn decode(frame: &[u8]) -> Result<Self, Invalid> {
        if !(5..=MAX_PAYLOAD + 4).contains(&frame.len())
            || frame[..4] != ((frame.len() - 4) as u32).to_be_bytes()
        {
            return Err(Invalid);
        }
        serde_json::from_slice::<Shape>(&frame[4..]).map_err(|_| Invalid)?;
        let message: Self = serde_json::from_slice(&frame[4..]).map_err(|_| Invalid)?;
        message.validate()?;
        Ok(message)
    }
}
