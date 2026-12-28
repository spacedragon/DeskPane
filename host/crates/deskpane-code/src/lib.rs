//! One exchange on a QUIC connection. Callers own admission, attempt accounting,
//! storage and transport. Each state is consumed at its next transition.
mod input;
use deskpane_protocol::code::{Bytes, Device, Entry, Kind, Message};
pub use input::{Code, Number};
use iroh_base::{EndpointId, SecretKey, Signature};
use opaque_ke::*;
use rand::rngs::OsRng;
use zeroize::{Zeroize, Zeroizing};

#[derive(Debug, PartialEq, Eq)]
pub struct Invalid;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Purpose {
    Temporary,
    LongTerm,
}

struct Suite;
impl CipherSuite for Suite {
    type OprfCs = Ristretto255;
    type KeyExchange = TripleDh<Ristretto255, sha2::Sha512>;
    type Ksf = ksf::Identity;
}

pub const EXPORTER_LABEL: &[u8] = b"EXPORTER-deskpane-code-1";
const DOMAIN: &[u8] = b"deskpane/code/1";

pub struct Connection {
    host: EndpointId,
    client: EndpointId,
    exporter: Bytes<32>,
}

impl Connection {
    /// IDs must come from the authenticated transport in role order.
    pub fn new(host: EndpointId, client: EndpointId, exporter: Bytes<32>) -> Self {
        Self {
            host,
            client,
            exporter,
        }
    }
    fn ids(&self) -> Identifiers<'_> {
        Identifiers {
            client: Some(self.client.as_bytes()),
            server: Some(self.host.as_bytes()),
        }
    }
    fn context(&self, purpose: Purpose, number: Option<Number>) -> Zeroizing<Vec<u8>> {
        let mut context = Zeroizing::new(Vec::with_capacity(160));
        let role: &[u8] = match purpose {
            Purpose::Temporary => b"temporary",
            Purpose::LongTerm => b"long-term",
        };
        for field in [
            DOMAIN,
            role,
            self.host.as_bytes(),
            self.client.as_bytes(),
            number.as_ref().map_or("", Number::digits).as_bytes(),
            &self.exporter.0,
        ] {
            context.extend((field.len() as u16).to_be_bytes());
            context.extend(field);
        }
        context
    }
}

fn number(entry: &Option<Entry>) -> Result<Option<Number>, Invalid> {
    match entry {
        Some(Entry::Number(n)) => Number::canonical(n).map(Some),
        _ => Ok(None),
    }
}

pub struct Client {
    state: ClientLogin<Suite>,
    code: Code,
    connection: Connection,
    number: Option<Number>,
    expected: Option<Purpose>,
}

impl Client {
    pub fn start(
        connection: Connection,
        code: Code,
        entry: Option<Entry>,
    ) -> Result<(Self, Message), Invalid> {
        Self::begin(connection, code, entry, None)
    }
    pub fn retry(
        connection: Connection,
        code: Code,
        stored: Purpose,
    ) -> Result<(Self, Message), Invalid> {
        Self::begin(connection, code, None, Some(stored))
    }
    fn begin(
        connection: Connection,
        code: Code,
        entry: Option<Entry>,
        expected: Option<Purpose>,
    ) -> Result<(Self, Message), Invalid> {
        let number = number(&entry)?;
        let retry = expected.map(|_| Bytes(*connection.client.as_bytes()));
        let r = ClientLogin::<Suite>::start(&mut OsRng, &code.0).map_err(|_| Invalid)?;
        Ok((
            Self {
                state: r.state,
                connection,
                code,
                number,
                expected,
            },
            Message::CodeStart {
                version: 1,
                entry,
                retry,
                ke1: Bytes(r.message.serialize()[..].try_into().map_err(|_| Invalid)?),
            },
        ))
    }
    pub fn check(self, reply: Message) -> Result<Verified, Invalid> {
        let Message::CodeReply { ke2 } = reply else {
            return Err(Invalid);
        };
        let response = CredentialResponse::deserialize(&ke2.0).map_err(|_| Invalid)?;
        for purpose in [Purpose::Temporary, Purpose::LongTerm] {
            if self.expected.is_some_and(|p| p != purpose) {
                continue;
            }
            let context = self.connection.context(purpose, self.number);
            let params =
                ClientLoginFinishParameters::new(Some(&context), self.connection.ids(), None);
            if let Ok(mut result) =
                self.state
                    .clone()
                    .finish(&mut OsRng, &self.code.0, response.clone(), params)
            {
                result.session_key.zeroize();
                result.export_key.zeroize();
                return Ok(Verified {
                    retry: self.expected.is_some(),
                    client: self.connection.client,
                    purpose,
                    context,
                    ke3: Bytes(
                        result.message.serialize()[..]
                            .try_into()
                            .map_err(|_| Invalid)?,
                    ),
                });
            }
        }
        Err(Invalid)
    }
}

/// Store the chosen identity for this purpose before sending the finish.
pub struct Verified {
    retry: bool,
    client: EndpointId,
    purpose: Purpose,
    context: Zeroizing<Vec<u8>>,
    ke3: Bytes<64>,
}
impl Verified {
    pub fn purpose(&self) -> Purpose {
        self.purpose
    }
    pub fn finish(
        self,
        name: String,
        kind: Kind,
        key: Option<&SecretKey>,
    ) -> Result<Message, Invalid> {
        if key.is_some() != needs_device(self.purpose, kind, self.retry)
            || key.is_some_and(|k| k.public() == self.client)
        {
            return Err(Invalid);
        }
        let device = key.map(|k| Device {
            key: Bytes(*k.public().as_bytes()),
            signature: Bytes(k.sign(&self.context).to_bytes()),
        });
        Ok(Message::CodeFinish {
            ke3: self.ke3,
            name,
            kind,
            device,
        })
    }
}

/// Validate the start before selecting a record or charging an attempt.
pub struct Request {
    connection: Connection,
    number: Option<Number>,
    entry: Option<Entry>,
    retry: bool,
    ke1: Bytes<96>,
}
impl Request {
    pub fn parse(connection: Connection, start: Message) -> Result<Self, Invalid> {
        let Message::CodeStart {
            version: 1,
            entry,
            retry,
            ke1,
        } = start
        else {
            return Err(Invalid);
        };
        if retry
            .as_ref()
            .is_some_and(|id| &id.0 != connection.client.as_bytes())
        {
            return Err(Invalid);
        }
        let entry = if retry.is_some() { None } else { entry };
        Ok(Self {
            connection,
            number: number(&entry)?,
            entry,
            retry: retry.is_some(),
            ke1,
        })
    }
    pub fn entry(&self) -> Option<&Entry> {
        self.entry.as_ref()
    }
    pub fn retry_key(&self) -> Option<EndpointId> {
        self.retry.then_some(self.connection.client)
    }
    /// A retry needs its own kept record. None for a fresh attempt runs
    /// opaque-ke's unknown-user path with the same response format.
    pub fn answer(self, record: Option<(&Code, Purpose)>) -> Result<(Host, Message), Invalid> {
        if self.retry && record.is_none() {
            return Err(Invalid);
        }
        let request = CredentialRequest::deserialize(&self.ke1.0).map_err(|_| Invalid)?;
        let setup = ServerSetup::<Suite>::new(&mut OsRng);
        let ids = self.connection.ids();
        // Registration authenticates both identifiers. The fresh client ID
        // becomes available only on this connection.
        let (file, purpose) = if let Some((code, purpose)) = record {
            let reg =
                ClientRegistration::<Suite>::start(&mut OsRng, &code.0).map_err(|_| Invalid)?;
            let reply =
                ServerRegistration::start(&setup, reg.message, DOMAIN).map_err(|_| Invalid)?;
            let mut upload = reg
                .state
                .finish(
                    &mut OsRng,
                    &code.0,
                    reply.message,
                    ClientRegistrationFinishParameters::new(ids, None),
                )
                .map_err(|_| Invalid)?;
            upload.export_key.zeroize();
            (Some(ServerRegistration::finish(upload.message)), purpose)
        } else {
            (None, Purpose::Temporary)
        };
        let context = self.connection.context(purpose, self.number);
        let params = ServerLoginParameters {
            context: Some(&context),
            identifiers: ids,
        };
        let result = ServerLogin::start(&mut OsRng, &setup, file, request, DOMAIN, params)
            .map_err(|_| Invalid)?;
        Ok((
            Host {
                retry: self.retry,
                connection: self.connection,
                state: result.state,
                context,
                purpose: record.map(|r| r.1),
            },
            Message::CodeReply {
                ke2: Bytes(
                    result.message.serialize()[..]
                        .try_into()
                        .map_err(|_| Invalid)?,
                ),
            },
        ))
    }
}

pub struct Host {
    retry: bool,
    connection: Connection,
    state: ServerLogin<Suite>,
    context: Zeroizing<Vec<u8>>,
    purpose: Option<Purpose>,
}

// On retry the transport key selects the kept result. Never let a retry
// substitute another identity for the original pairing.
fn needs_device(purpose: Purpose, kind: Kind, retry: bool) -> bool {
    !retry && purpose == Purpose::LongTerm && kind == Kind::App
}

pub struct Admission {
    pub purpose: Purpose,
    pub identity: EndpointId,
    pub kind: Kind,
    pub name: String,
}
impl Host {
    pub fn verify(self, finish: Message) -> Result<Admission, Invalid> {
        let Message::CodeFinish {
            ke3,
            kind,
            name,
            device,
        } = finish
        else {
            return Err(Invalid);
        };
        let message = CredentialFinalization::deserialize(&ke3.0).map_err(|_| Invalid)?;
        let params = ServerLoginParameters {
            context: Some(&self.context),
            identifiers: self.connection.ids(),
        };
        self.state
            .finish(message, params)
            .map_err(|_| Invalid)?
            .session_key
            .zeroize();
        let purpose = self.purpose.ok_or(Invalid)?;
        if device.is_some() != needs_device(purpose, kind, self.retry) {
            return Err(Invalid);
        }
        let identity = if let Some(device) = device {
            let id = EndpointId::from_bytes(&device.key.0).map_err(|_| Invalid)?;
            if id == self.connection.client {
                return Err(Invalid);
            }
            id.verify(&self.context, &Signature::from_bytes(&device.signature.0))
                .map_err(|_| Invalid)?;
            id
        } else {
            self.connection.client
        };
        Ok(Admission {
            purpose,
            identity,
            kind,
            name,
        })
    }
}

#[cfg(test)]
mod tests;
