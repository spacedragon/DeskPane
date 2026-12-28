//! One exchange on a QUIC connection, or on a TLS 1.3 connection if only TCP
//! works. Callers own admission, attempt accounting, storage and transport.
//! Each state is consumed at its next transition.
mod input;
use deskpane_protocol::code::{Bytes, Device, Entry, Kind, Message, Reason};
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
/// Stands for the client, which proves no key before its finish.
const TLS: &[u8] = b"tls";

pub struct Connection {
    /// The key of the Host, or the SHA-256 of its certificate over TLS.
    host: [u8; 32],
    /// `None` over TLS.
    client: Option<EndpointId>,
    exporter: Bytes<32>,
}

impl Connection {
    /// IDs must come from the authenticated transport in role order.
    pub fn new(host: EndpointId, client: EndpointId, exporter: Bytes<32>) -> Self {
        Self {
            host: *host.as_bytes(),
            client: Some(client),
            exporter,
        }
    }
    /// `certificate` is the SHA-256 of what the Host presented in this TLS 1.3
    /// connection. TLS 1.2 has no exporter that binds the handshake.
    pub fn tls(certificate: [u8; 32], exporter: Bytes<32>) -> Self {
        Self {
            host: certificate,
            client: None,
            exporter,
        }
    }
    fn client_id(&self) -> &[u8] {
        self.client.as_ref().map_or(TLS, |id| id.as_bytes())
    }
    fn ids(&self) -> Identifiers<'_> {
        Identifiers {
            client: Some(self.client_id()),
            server: Some(&self.host),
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
            &self.host,
            self.client_id(),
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
    /// Over TLS the Host checks the entry of a retry like that of a new
    /// attempt. Over QUIC the key has proven who asks, so it is left out.
    pub fn retry_with(
        connection: Connection,
        code: Code,
        stored: Purpose,
        attempt: Attempt,
        entry: Option<Entry>,
    ) -> Result<(Self, Message), Invalid> {
        let entry = entry.filter(|_| connection.client.is_none());
        Self::begin(connection, code, entry, Some(stored), attempt)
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
    client: Option<EndpointId>,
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
        if key.is_some() != needs_device(self.purpose, kind, self.retry, self.client.is_none())
            || key.is_some_and(|k| Some(k.public()) == self.client)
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

/// Local, unforgeable link between a parsed request and its KE3 result.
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
    /// The key that the transport has proven. TLS proves none.
    pub fn peer(&self) -> Option<EndpointId> {
        self.connection.client
    }
    pub fn over_tls(&self) -> bool {
        self.connection.client.is_none()
    }
    pub fn is_retry(&self) -> bool {
        self.retry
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
        let entry = entry.filter(|_| !retry || connection.client.is_none());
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
        self.connection.client.filter(|_| self.retry)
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
    ) -> Result<(Host, Message), Reason> {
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

// On retry over QUIC the transport key selects the kept result. Over TLS only
// this signature tells who asks. Never let a retry substitute another identity
// for the original pairing.
fn needs_device(purpose: Purpose, kind: Kind, retry: bool, tls: bool) -> bool {
    purpose == Purpose::LongTerm && (tls || (!retry && kind == Kind::App))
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
            // The result of one kind of connection is never repeated over the
            // other one. Over TLS the finish has to prove the device.
            && match request.connection.client {
                Some(_) => a.transport.is_some()
                    && (a.transport == request.connection.client || a.identity == request.connection.client),
                None => a.transport.is_none(),
            }
    }
    pub fn attempt(&self) -> Attempt {
        self.original.attempt
    }
}

#[derive(Clone)]
pub struct Admission {
    tag: std::sync::Arc<()>,
    host: [u8; 32],
    transport: Option<EndpointId>,
    pub attempt: Attempt,
    pub purpose: Purpose,
    /// `None` only for a temporary code over TLS, which nobody can use.
    pub identity: Option<EndpointId>,
    pub kind: Kind,
    pub name: String,
}
/// What every such name begins with. Nobody else may use one.
pub const TLS_PREFIX: &str = "tls:";
/// The name of a device that proved its key in an exchange over TLS. It is
/// apart from the name that the same key has over QUIC, because later TLS
/// connections prove only the token.
pub fn tls_device_id(device: &EndpointId) -> String {
    format!("{TLS_PREFIX}{device}")
}

impl Admission {
    /// Where the pairing of this device is kept.
    pub fn device(&self) -> Option<[u8; 32]> {
        use sha2::{Digest, Sha256};
        let id = self.identity?;
        Some(match self.over_tls() {
            true => Sha256::digest(tls_device_id(&id)).into(),
            false => *id.as_bytes(),
        })
    }
    pub fn over_tls(&self) -> bool {
        self.transport.is_none()
    }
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
    /// `RetryUnknown` means that a retry over TLS knew the code but did not
    /// prove the device of the original pairing. Everything else is `Refused`.
    pub fn verify(self, finish: Message) -> Result<Admission, Reason> {
        let Message::CodeFinish {
            ke3,
            kind,
            name,
            device,
        } = finish
        else {
            return Err(Reason::Refused);
        };
        let message = CredentialFinalization::deserialize(&ke3.0).map_err(|_| Reason::Refused)?;
        let params = ServerLoginParameters {
            context: Some(&self.context),
            identifiers: self.connection.ids(),
        };
        self.state
            .finish(message, params)
            .map_err(|_| Reason::Refused)?
            .session_key
            .zeroize();
        let purpose = self.purpose.ok_or(Reason::Refused)?;
        let tls = self.connection.client.is_none();
        let failed = match &self.original {
            Some(_) if tls => Reason::RetryUnknown,
            _ => Reason::Refused,
        };
        // Whatever comes with a temporary code over TLS, the answer is the same.
        if !(tls && purpose == Purpose::Temporary)
            && device.is_some() != needs_device(purpose, kind, self.original.is_some(), tls)
        {
            return Err(failed);
        }
        let proven = match device {
            _ if tls && purpose == Purpose::Temporary => None,
            None => self.connection.client,
            Some(device) => {
                let id = EndpointId::from_bytes(&device.key.0).map_err(|_| failed)?;
                if Some(id) == self.connection.client {
                    return Err(failed);
                }
                id.verify(&self.context, &Signature::from_bytes(&device.signature.0))
                    .map_err(|_| failed)?;
                Some(id)
            }
        };
        if let Some(mut original) = self.original {
            if kind != original.kind || (tls && proven != original.identity) {
                return Err(failed);
            }
            original.tag = self.tag.0;
            return Ok(original);
        }
        Ok(Admission {
            tag: self.tag.0,
            attempt: self.attempt,
            host: self.connection.host,
            transport: self.connection.client,
            purpose,
            identity: proven,
            kind,
            name,
        })
    }
}

#[cfg(test)]
mod tests;
