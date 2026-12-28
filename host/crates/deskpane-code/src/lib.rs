//! One exchange on a QUIC connection. Callers own admission, attempt accounting,
//! storage and transport. Each state is consumed at its next transition.
mod input;
use deskpane_protocol::code::{Bytes, Device, Entry, Kind, Message};
pub use input::{Code, Number};
use iroh_base::{EndpointId, SecretKey, Signature};
use opaque_ke::*;
use rand::{rngs::OsRng, RngCore};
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
    fn context(
        &self,
        purpose: Purpose,
        number: Option<Number>,
        attempt: Attempt,
        retry: bool,
    ) -> Zeroizing<Vec<u8>> {
        let mut context = Zeroizing::new(Vec::with_capacity(192));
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
            &attempt,
            &[u8::from(retry)],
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

/// Public record selector. Authentication also requires a matching QUIC key and code.
pub type Attempt = [u8; 16];

pub struct Client {
    attempt: Attempt,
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
        let mut attempt = [0; 16];
        OsRng.fill_bytes(&mut attempt);
        Self::begin(connection, code, entry, None, attempt)
    }
    pub fn retry(
        connection: Connection,
        code: Code,
        stored: Purpose,
        attempt: Attempt,
    ) -> Result<(Self, Message), Invalid> {
        Self::begin(connection, code, None, Some(stored), attempt)
    }
    fn begin(
        connection: Connection,
        code: Code,
        entry: Option<Entry>,
        expected: Option<Purpose>,
        attempt: Attempt,
    ) -> Result<(Self, Message), Invalid> {
        let number = number(&entry)?;
        let retry = expected.is_some();
        let r = ClientLogin::<Suite>::start(&mut OsRng, &code.0).map_err(|_| Invalid)?;
        Ok((
            Self {
                state: r.state,
                connection,
                code,
                number,
                expected,
                attempt,
            },
            Message::CodeStart {
                version: 1,
                entry,
                attempt: Bytes(attempt),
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
            let context = self.connection.context(
                purpose,
                self.number,
                self.attempt,
                self.expected.is_some(),
            );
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
                    attempt: self.attempt,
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
    attempt: Attempt,
    retry: bool,
    client: EndpointId,
    purpose: Purpose,
    context: Zeroizing<Vec<u8>>,
    ke3: Bytes<64>,
}
impl Verified {
    pub fn attempt(&self) -> Attempt {
        self.attempt
    }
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
            name: deskpane_protocol::code::clean_name(&name),
            kind,
            device,
        })
    }
}

/// Local, unforgeable link between a parsed QUIC request and its KE3 result.
pub struct RequestTag(std::sync::Arc<()>);
/// Validate the start before selecting a record or charging an attempt.
pub struct Request {
    tag: RequestTag,
    attempt: Attempt,
    connection: Connection,
    number: Option<Number>,
    entry: Option<Entry>,
    retry: bool,
    ke1: Bytes<96>,
}
impl Request {
    pub fn tag(&self) -> RequestTag {
        RequestTag(self.tag.0.clone())
    }
    pub fn peer(&self) -> EndpointId {
        self.connection.client
    }
    pub fn parse(connection: Connection, start: Message) -> Result<Self, Invalid> {
        let Message::CodeStart {
            version: 1,
            entry,
            attempt,
            retry,
            ke1,
        } = start
        else {
            return Err(Invalid);
        };
        let entry = if retry { None } else { entry };
        Ok(Self {
            tag: RequestTag(std::sync::Arc::new(())),
            connection,
            number: number(&entry)?,
            entry,
            attempt: attempt.0,
            retry,
            ke1,
        })
    }
    pub fn attempt(&self) -> Attempt {
        self.attempt
    }
    pub fn entry(&self) -> Option<&Entry> {
        self.entry.as_ref()
    }
    pub fn retry_key(&self) -> Option<EndpointId> {
        self.retry.then_some(self.connection.client)
    }
    /// Fresh attempts only. None uses opaque-ke's unknown-user path.
    pub fn answer(self, record: Option<(&Code, Purpose)>) -> Result<(Host, Message), Invalid> {
        if self.retry {
            return Err(Invalid);
        }
        self.respond(record, None)
    }

    /// Supply only the current, unexpired record with remaining attempts.
    /// A missing or mismatched selector never falls back to the unused code.
    pub fn answer_retry(
        self,
        kept: Option<&Kept>,
    ) -> Result<(Host, Message), deskpane_protocol::code::Reason> {
        use deskpane_protocol::code::Reason;
        if !self.retry {
            return Err(Reason::Refused);
        }
        let kept = kept
            .filter(|k| k.matches(&self))
            .ok_or(Reason::RetryUnknown)?;
        self.respond(
            Some((&kept.code, kept.original.purpose)),
            Some(kept.original.clone()),
        )
        .map_err(|_| Reason::Refused)
    }
    fn respond(
        self,
        record: Option<(&Code, Purpose)>,
        original: Option<Admission>,
    ) -> Result<(Host, Message), Invalid> {
        let request = CredentialRequest::deserialize(&self.ke1.0).map_err(|_| Invalid)?;
        let setup = ServerSetup::<Suite>::new(&mut OsRng);
        let ids = self.connection.ids();
        // Registration authenticates both identifiers. The fresh client ID
        // becomes available only on this connection.
        // Run the same registration for an absent credential. The random
        // code is disposable and purpose remains None in the verifier.
        let dummy;
        let (code, purpose) = match record {
            Some(pair) => pair,
            None => {
                dummy = Code::generate();
                (&dummy, Purpose::Temporary)
            }
        };
        let file = {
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
            Some(ServerRegistration::finish(upload.message))
        };
        let context = self
            .connection
            .context(purpose, self.number, self.attempt, self.retry);
        let params = ServerLoginParameters {
            context: Some(&context),
            identifiers: ids,
        };
        let result = ServerLogin::start(&mut OsRng, &setup, file, request, DOMAIN, params)
            .map_err(|_| Invalid)?;
        Ok((
            Host {
                tag: self.tag,
                original,
                attempt: self.attempt,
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
    tag: RequestTag,
    original: Option<Admission>,
    attempt: Attempt,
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

/// One active result. Replace this value only after a successful save for
/// the same device. Dropping the old record clears its code.
pub struct Kept {
    original: Admission,
    code: Code,
}
impl Kept {
    pub fn matches(&self, request: &Request) -> bool {
        let a = &self.original;
        request.retry
            && a.attempt == request.attempt
            && a.host == request.connection.host
            && (a.transport == request.connection.client || a.identity == request.connection.client)
    }
    pub fn attempt(&self) -> Attempt {
        self.original.attempt
    }
}

#[derive(Clone)]
pub struct Admission {
    tag: std::sync::Arc<()>,
    host: EndpointId,
    transport: EndpointId,
    pub attempt: Attempt,
    pub purpose: Purpose,
    pub identity: EndpointId,
    pub kind: Kind,
    pub name: String,
}
impl Admission {
    pub fn belongs_to(&self, tag: &RequestTag) -> bool {
        std::sync::Arc::ptr_eq(&self.tag, &tag.0)
    }
    pub fn keep(self, code: Code) -> Kept {
        Kept {
            original: self,
            code,
        }
    }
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
        if device.is_some() != needs_device(purpose, kind, self.original.is_some()) {
            return Err(Invalid);
        }
        if let Some(mut original) = self.original {
            if kind != original.kind {
                return Err(Invalid);
            }
            original.tag = self.tag.0;
            return Ok(original);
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
            tag: self.tag.0,
            attempt: self.attempt,
            host: self.connection.host,
            transport: self.connection.client,
            purpose,
            identity,
            kind,
            name,
        })
    }
}

#[cfg(test)]
mod tests;
