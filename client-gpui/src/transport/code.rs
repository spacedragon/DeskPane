//! The client side of the one-time code exchange, see "One-time code exchange"
//! in `protocol/schema.md`. `deskpane_code` holds the cryptography.
use std::{net::SocketAddr, sync::Arc, time::Duration};

use deskpane_code::{Attempt, Client, Code, Connection as Bound, EXPORTER_LABEL, Number, Purpose};
use deskpane_i18n as tr;
use deskpane_iroh::{
    Connection, Endpoint, EndpointAddr, EndpointId, EndpointTicket, PREFIX, RelayMode, SecretKey,
    device_id,
    iroh::endpoint::{
        ConnectError, ConnectingError, ConnectionError, RecvStream, SendStream, TransportErrorCode,
    },
    parse_ticket,
};
use deskpane_protocol::code::{Bytes, Entry, Kind, MAX_PAYLOAD, Message, Reason};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use zeroize::Zeroizing;

use super::{
    IrohTransport, TlsTcpTransport, TransportError, TransportTarget,
    directory::{Directory, Lookup},
    iroh::SharedEndpoint,
};
use crate::model::{
    pending::{Pending, PendingStore},
    store::{PairedHostRecord, VISIT},
};

const ALPN: &[u8] = b"deskpane/code/1";
/// TLS alert 120. A Host without this protocol ends the handshake with it.
const NO_APPLICATION_PROTOCOL: u8 = 120;
const EXCHANGE: Duration = Duration::from_secs(30);
const DIAL: Duration = Duration::from_secs(12);
/// A network that lets only TCP through never answers over UDP. Many tests at
/// once can keep a Host on the same computer busy for longer.
const DIAL_ADDRESS: Duration = Duration::from_secs(if cfg!(test) { 15 } else { 3 });
/// Waits before repeating an attempt whose result was lost.
const REPEAT: [u64; 5] = [1, 2, 3, 5, 8];

/// How the user found the Host. None of them has to be trusted.
#[derive(Clone)]
pub enum Way {
    Number(Number),
    /// The address of a discovered Host.
    Nearby(String),
    Address { host: String, port: u16 },
}

/// An attempt that the Host may have accepted without the answer arriving.
#[derive(Clone)]
pub struct Unconfirmed {
    pub attempt: Attempt,
    pub purpose: Purpose,
    pub address: String,
    /// The key of the attempt, or `None` for the device key that it proved.
    pub key: Option<SecretKey>,
}

impl Unconfirmed {
    pub fn host(&self) -> Option<EndpointId> {
        Some(parse_ticket(self.address.strip_prefix(PREFIX)?).ok()?.id)
    }
}

impl From<Pending> for Unconfirmed {
    fn from(entry: Pending) -> Self {
        Self {
            attempt: entry.attempt,
            purpose: Purpose::LongTerm,
            address: entry.address,
            key: None,
        }
    }
}

pub enum Plan {
    /// Always a fresh key and a fresh attempt.
    New(Way),
    Retry(Box<Unconfirmed>),
}

pub struct Request {
    pub plan: Plan,
    /// As the user typed it.
    pub code: Zeroizing<String>,
    /// The name of this device.
    pub name: String,
}

#[derive(Clone)]
pub struct Granted {
    pub attempt: Attempt,
    pub record: PairedHostRecord,
    /// The only copy of the key of a temporary visit.
    pub visit: Option<IrohTransport>,
}

impl std::fmt::Debug for Granted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Granted")
    }
}

#[derive(Clone)]
pub enum Failure {
    NumberUnknown,
    DirectoryUnavailable,
    NoAnswer,
    AddressUnreachable,
    /// The Host answers over TCP, but not on this UDP port. The reason may be
    /// the network, a firewall or the Host.
    UdpSilent(u16),
    /// The Host answers over TCP and says that it has no endpoint for codes.
    NoEndpoint,
    /// The Host refused before it looked at the code.
    NotAdmitted,
    /// Only the check of the Host's proof can tell.
    WrongCode,
    /// The code does not belong to the attempt that was repeated.
    WrongRetryCode,
    CodeUsed,
    /// The Host works on too many exchanges. The code was not looked at.
    Busy,
    /// The code is right, but the Host has no room for another device or guest.
    Full,
    /// The code is right, but the Host did not complete the pairing.
    NotCompleted,
    RetryUnknown,
    /// The Host does not know this exchange.
    OldHost,
    /// Six digits, but the Host knows this exchange.
    OldCode,
    /// The Host may have accepted. A long-term attempt is also on disk.
    Unfinished(Box<Unconfirmed>),
    Other(String),
}

impl std::fmt::Debug for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::NumberUnknown => "NumberUnknown",
            Self::DirectoryUnavailable => "DirectoryUnavailable",
            Self::NoAnswer => "NoAnswer",
            Self::AddressUnreachable => "AddressUnreachable",
            Self::UdpSilent(_) => "UdpSilent",
            Self::NoEndpoint => "NoEndpoint",
            Self::NotAdmitted => "NotAdmitted",
            Self::WrongCode => "WrongCode",
            Self::WrongRetryCode => "WrongRetryCode",
            Self::CodeUsed => "CodeUsed",
            Self::Busy => "Busy",
            Self::Full => "Full",
            Self::NotCompleted => "NotCompleted",
            Self::RetryUnknown => "RetryUnknown",
            Self::OldHost => "OldHost",
            Self::OldCode => "OldCode",
            Self::Unfinished(_) => "Unfinished",
            Self::Other(_) => "Other",
        })
    }
}

/// Six digits belong to the previous protocol and never enter this one.
pub fn is_old_code(code: &str) -> bool {
    let mut digits = code.chars().filter(|c| !matches!(c, ' ' | '-'));
    digits.by_ref().take(6).filter(char::is_ascii_digit).count() == 6 && digits.next().is_none()
}

/// Where a test loses the connection.
#[cfg(test)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Cut {
    /// The app ends between the pending entry and `code_finish`.
    BeforeFinish,
    /// The app ends before it reads the result.
    BeforeResult,
    /// Only the connection ends, the app stays open.
    LostResult,
}

#[derive(Clone)]
pub struct Codes {
    pub device: IrohTransport,
    pub directory: Arc<Directory>,
    pub pending: Arc<PendingStore>,
    #[cfg(test)]
    pub cut: Option<Cut>,
}

/// Why an exchange ended without a result.
enum Stop {
    /// Before the client proved the code. Nothing was stored.
    Early(Failure),
    /// The Host refused the proof, or no longer knows the attempt.
    Refused(Failure),
    /// The proof was sent, but no answer came.
    Lost,
}

struct Found {
    addr: EndpointAddr,
    entry: Option<Entry>,
    wait: Duration,
    /// The port that a manual address reported.
    udp: Option<u16>,
}

/// One connection for one exchange.
struct Line<'a> {
    connection: &'a Connection,
    me: EndpointId,
    code: &'a str,
    name: &'a str,
}

impl Codes {
    pub fn new(device: IrohTransport, directory: Arc<Directory>, pending: Arc<PendingStore>) -> Self {
        Self {
            device,
            directory,
            pending,
            #[cfg(test)]
            cut: None,
        }
    }

    pub async fn run(&self, request: Request) -> Result<Granted, Failure> {
        let Request { plan, code, name } = request;
        match plan {
            Plan::New(way) => self.start(way, &code, &name).await,
            Plan::Retry(attempt) => match self.repeat(&attempt, &code, &name).await {
                Err(Failure::WrongCode) => Err(Failure::WrongRetryCode),
                result => result,
            },
        }
    }

    async fn start(&self, way: Way, code: &str, name: &str) -> Result<Granted, Failure> {
        let mut found = self.find(&way).await?;
        let key = SecretKey::generate();
        let visit = IrohTransport::visit(key.clone());
        let (endpoint, lan) = reach(&way, &visit, &mut found.addr).await?;
        // A Host without a free pass is busy. From here it would refuse.
        if matches!(way, Way::Address { .. }) && !lan && found.entry.is_none() {
            return Err(Failure::Busy);
        }
        let result = self.offer(&way, found, &endpoint, lan, key, code, name).await;
        let (attempt, address, purpose, message) = result?;
        let visit = (purpose == Purpose::Temporary).then(|| visit.keeping(endpoint));
        Ok(granted(attempt, address, message, visit))
    }

    async fn offer(
        &self,
        way: &Way,
        found: Found,
        endpoint: &Arc<SharedEndpoint>,
        lan: bool,
        key: SecretKey,
        code: &str,
        name: &str,
    ) -> Result<(Attempt, String, Purpose, Message), Failure> {
        let Found { addr, entry, wait, udp } = found;
        let address = format!("{PREFIX}{}", EndpointTicket::new(addr.clone()));
        let connection = match dial(&endpoint.0, addr.clone(), wait).await {
            Err(failure) => {
                if let (Failure::NoAnswer, Some(port)) = (&failure, udp) {
                    return Err(Failure::UdpSilent(port));
                }
                if matches!((way, &failure), (Way::Number(_), Failure::NoAnswer)) {
                    self.directory.forget_number();
                }
                return Err(failure);
            }
            Ok(connection) => connection,
        };
        // The Host admits an exchange without number or pass only on a path
        // that both sides know to be local. It would call the code wrong.
        if lan
            && !deskpane_iroh::loopback_only()
            && deskpane_iroh::approval::wait_lan(&connection).await.is_err()
            && entry.is_none()
        {
            return Err(match way {
                Way::Address { .. } => Failure::Busy,
                _ => Failure::Other(tr::lan_direct_unverifiable().into()),
            });
        }
        let line = Line { connection: &connection, me: key.public(), code, name };
        let mut proven = None;
        let result = self.exchange(&line, Ok(entry), &address, &mut proven).await;
        connection.close(0u32.into(), b"done");
        let (attempt, purpose) = match (&result, proven) {
            (Err(Stop::Early(_)), _) | (_, None) => ([0; 16], Purpose::Temporary),
            (_, Some(proven)) => proven,
        };
        match result {
            Ok(message) => return Ok((attempt, address, purpose, message)),
            Err(Stop::Early(failure)) => {
                // The number may belong to another Host by now.
                if matches!((way, &failure), (Way::Number(_), Failure::NotAdmitted)) {
                    self.directory.forget_number();
                }
                return Err(failure);
            }
            Err(Stop::Refused(failure)) => {
                self.forget(&attempt).await;
                return Err(failure);
            }
            Err(Stop::Lost) => {}
        }
        // The code and the fresh key are still here, so the app can ask again.
        let lost = Unconfirmed { attempt, purpose, address: address.clone(), key: Some(key) };
        #[cfg(test)]
        if !matches!(self.cut, None | Some(Cut::LostResult)) {
            return Err(Failure::Unfinished(Box::new(lost)));
        }
        for wait in REPEAT {
            tokio::time::sleep(Duration::from_secs(wait)).await;
            match self.again(&lost, endpoint, code, name).await {
                Ok(message) => return Ok((attempt, address, purpose, message)),
                // Asking again could only hide why.
                Err(Stop::Refused(failure)) => return Err(failure),
                Err(Stop::Early(_) | Stop::Lost) => {}
            }
        }
        Err(Failure::Unfinished(Box::new(lost)))
    }

    async fn repeat(
        &self,
        lost: &Unconfirmed,
        code: &str,
        name: &str,
    ) -> Result<Granted, Failure> {
        let addr = lost.address.strip_prefix(PREFIX).and_then(|t| parse_ticket(t).ok());
        let addr = addr.ok_or(Failure::RetryUnknown)?;
        let visit = lost.key.clone().map(IrohTransport::visit);
        let transport = visit.as_ref().unwrap_or(&self.device);
        let endpoint = transport.endpoint(&addr).await.map_err(Failure::Other)?;
        let result = self.again(lost, &endpoint, code, name).await.map_err(|stop| match stop {
            Stop::Early(failure) | Stop::Refused(failure) => failure,
            Stop::Lost => Failure::Unfinished(Box::new(lost.clone())),
        })?;
        let visit = visit.filter(|_| lost.purpose == Purpose::Temporary);
        let visit = visit.map(|visit| visit.keeping(endpoint));
        Ok(granted(lost.attempt, lost.address.clone(), result, visit))
    }

    /// Asks once for the result of an earlier attempt. This never becomes a
    /// new attempt, and only a final answer deletes the pending entry.
    async fn again(
        &self,
        lost: &Unconfirmed,
        endpoint: &SharedEndpoint,
        code: &str,
        name: &str,
    ) -> Result<Message, Stop> {
        let addr = lost.address.strip_prefix(PREFIX).and_then(|t| parse_ticket(t).ok());
        let addr = addr.ok_or(Stop::Refused(Failure::RetryUnknown))?;
        let connection = dial(&endpoint.0, addr, DIAL).await.map_err(Stop::Early)?;
        let line = Line { connection: &connection, me: endpoint.0.id(), code, name };
        let result = self
            .exchange(&line, Err((lost.purpose, lost.attempt)), &lost.address, &mut None)
            .await;
        connection.close(0u32.into(), b"done");
        if matches!(result, Err(Stop::Refused(_))) {
            self.forget(&lost.attempt).await;
        }
        result
    }

    async fn forget(&self, attempt: &Attempt) {
        let (store, attempt) = (self.pending.clone(), *attempt);
        // Network workers must not wait for the disk.
        let removed = tokio::task::spawn_blocking(move || store.remove(&attempt)).await;
        if let Ok(Err(err)) = removed {
            tracing::warn!(kind = ?err.kind(), "could not delete a pairing attempt");
        }
    }

    /// `start` is the entry of a new attempt, or the attempt to repeat.
    /// `proven` is set as soon as the Host has proven that it knows the code.
    async fn exchange(
        &self,
        line: &Line<'_>,
        start: Result<Option<Entry>, (Purpose, Attempt)>,
        address: &str,
        proven: &mut Option<(Attempt, Purpose)>,
    ) -> Result<Message, Stop> {
        let mut sent = false;
        let work = self.messages(line, start, address, proven, &mut sent);
        match tokio::time::timeout(EXCHANGE, work).await {
            Ok(result) => result,
            Err(_) if sent => Err(Stop::Lost),
            Err(_) => Err(Stop::Early(Failure::NoAnswer)),
        }
    }

    async fn messages(
        &self,
        line: &Line<'_>,
        start: Result<Option<Entry>, (Purpose, Attempt)>,
        address: &str,
        proven: &mut Option<(Attempt, Purpose)>,
        sent: &mut bool,
    ) -> Result<Message, Stop> {
        let early = |failure| Stop::Early(failure);
        // Only now is it known whether the Host understands this exchange.
        if is_old_code(line.code) {
            return Err(early(Failure::OldCode));
        }
        let code = Code::parse(line.code).map_err(|_| early(Failure::WrongCode))?;
        let mut exporter = Bytes([0; 32]);
        line.connection
            .export_keying_material(&mut exporter.0, EXPORTER_LABEL, b"")
            .map_err(|_| early(Failure::NoAnswer))?;
        let bound = Bound::new(line.connection.remote_id(), line.me, exporter);
        let retry = start.is_err();
        let (client, message) = match start {
            Ok(entry) => Client::start(bound, code, entry),
            Err((purpose, attempt)) => Client::retry(bound, code, purpose, attempt),
        }
        .map_err(|_| early(Failure::NoAnswer))?;
        let (mut send, mut recv) =
            line.connection.open_bi().await.map_err(|_| early(Failure::NoAnswer))?;
        write(&mut send, &message).await.ok_or(early(Failure::NoAnswer))?;
        let reply = read(&mut recv).await.ok_or(early(Failure::NoAnswer))?;
        if let Message::CodeError { reason } = reply {
            return Err(match reason {
                Reason::RetryUnknown if retry => Stop::Refused(Failure::RetryUnknown),
                Reason::Busy => early(Failure::Busy),
                // The Host has not looked at the code yet.
                _ => early(Failure::NotAdmitted),
            });
        }
        let verified = client.check(reply).map_err(|_| early(Failure::WrongCode))?;
        let (attempt, purpose) = (verified.attempt(), verified.purpose());
        let mut device = None;
        if purpose == Purpose::LongTerm && !retry {
            device = Some(self.device.secret().await.map_err(|e| early(Failure::Other(e)))?);
            // Without this entry a restart could not ask for the result.
            let store = self.pending.clone();
            let entry = Pending::new(attempt, address.to_owned());
            tokio::task::spawn_blocking(move || store.add(entry))
                .await
                .ok()
                .and_then(Result::ok)
                .ok_or_else(|| early(Failure::Other(tr::pairing_save_failed().into())))?;
        }
        *proven = Some((attempt, purpose));
        *sent = true;
        let finish = verified
            .finish(line.name.to_owned(), Kind::App, device.as_ref())
            .map_err(|_| Stop::Refused(Failure::NoAnswer))?;
        #[cfg(test)]
        if self.cut == Some(Cut::BeforeFinish) {
            return Err(Stop::Lost);
        }
        write(&mut send, &finish).await.ok_or(Stop::Lost)?;
        let result = read(&mut recv).await.ok_or(Stop::Lost)?;
        #[cfg(test)]
        if !retry && self.cut.is_some() {
            return Err(Stop::Lost);
        }
        match result {
            Message::CodeResult { .. } => Ok(result),
            // Busy answers a retry before its result is known to be gone.
            Message::CodeError { reason: Reason::Busy } if retry => Err(early(Failure::Busy)),
            Message::CodeError { reason } => Err(Stop::Refused(match reason {
                Reason::Refused => Failure::NotCompleted,
                Reason::Busy => Failure::Full,
                Reason::CodeUsed => Failure::CodeUsed,
                Reason::RetryUnknown => Failure::RetryUnknown,
            })),
            _ => Err(Stop::Lost),
        }
    }

    async fn find(&self, way: &Way) -> Result<Found, Failure> {
        match way {
            Way::Number(number) => match self.directory.number(number).await {
                Lookup::Found(addr) => Ok(Found {
                    addr,
                    entry: Some(Entry::Number(number.digits().into())),
                    wait: DIAL,
                    udp: None,
                }),
                Lookup::NotFound => Err(Failure::NumberUnknown),
                Lookup::Limited(_) | Lookup::Unavailable => Err(Failure::DirectoryUnavailable),
            },
            Way::Nearby(address) => {
                let ticket = address.strip_prefix(PREFIX).unwrap_or(address);
                let mut addr = parse_ticket(ticket).map_err(|_| Failure::NoAnswer)?;
                addr.addrs.retain(|a| a.is_ip());
                Ok(Found { addr, entry: None, wait: DIAL, udp: None })
            }
            Way::Address { host, port } => locate(host, *port).await,
        }
    }
}

/// The endpoint for a new exchange, and whether it is limited to the LAN.
///
/// A Host also has IPv6 addresses and relays, but it takes only a private IPv4
/// path for the LAN. So a Host in the LAN is reached over nothing else.
async fn reach(
    way: &Way,
    visit: &IrohTransport,
    addr: &mut EndpointAddr,
) -> Result<(Arc<SharedEndpoint>, bool), Failure> {
    if !matches!(way, Way::Number(_)) {
        let local = visit.try_bind(RelayMode::Disabled, Some(addr)).await.map_err(Failure::Other)?;
        if let Some(endpoint) = local {
            return Ok((Arc::new(SharedEndpoint(endpoint)), true));
        }
        if matches!(way, Way::Nearby(_)) {
            return Err(Failure::Other(tr::lan_only().into()));
        }
        // An address in a VPN, for example. The Host gave a pass for it.
    }
    Ok((visit.endpoint(addr).await.map_err(Failure::Other)?, false))
}

fn granted(attempt: Attempt, address: String, result: Message, visit: Option<IrohTransport>) -> Granted {
    let Message::CodeResult { host_name, token, .. } = result else {
        unreachable!("only a result ends an exchange well")
    };
    // The transport proved this key. The name and the token come from its owner.
    let id = parse_ticket(address.strip_prefix(PREFIX).unwrap_or(&address)).map(|a| a.id);
    let id = id.expect("the address was built from an endpoint");
    Granted {
        attempt,
        record: PairedHostRecord {
            host_id: match visit {
                // Two visits at one Host have different keys and tokens.
                Some(_) => format!("{VISIT}{id}-{:032x}", u128::from_be_bytes(attempt)),
                None => device_id(id),
            },
            host_name,
            address,
            port: 0,
            cert_fingerprint: id.to_string(),
            auth_token: token.0.clone(),
            clipboard_enabled: visit.is_none(),
            selected_display_id: None,
        },
        visit,
    }
}

async fn dial(endpoint: &Endpoint, addr: EndpointAddr, wait: Duration) -> Result<Connection, Failure> {
    match tokio::time::timeout(wait, endpoint.connect(addr, ALPN)).await {
        Ok(Ok(connection)) => Ok(connection),
        Ok(Err(err)) if speaks_no_codes(&err) => Err(Failure::OldHost),
        _ => Err(Failure::NoAnswer),
    }
}

fn speaks_no_codes(err: &ConnectError) -> bool {
    let source = match err {
        ConnectError::Connection { source, .. } => source,
        ConnectError::Connecting {
            source: ConnectingError::ConnectionError { source, .. }, ..
        } => source,
        _ => return false,
    };
    let code = match source {
        ConnectionError::ConnectionClosed(close) => close.error_code,
        ConnectionError::TransportError(err) => err.code,
        _ => return false,
    };
    code == TransportErrorCode::crypto(NO_APPLICATION_PROTOCOL)
}

/// Asks the owner of an address for its key. The answer is not trusted. The
/// exchange proves the key, and only the address of this connection is used.
async fn locate(host: &str, port: u16) -> Result<Found, Failure> {
    let target = TransportTarget::new(host, port, None);
    let (mut stream, _) = TlsTcpTransport::open(&target).await.map_err(|err| match err {
        TransportError::Config(reason) => Failure::Other(reason),
        _ => Failure::AddressUnreachable,
    })?;
    let ip = stream.get_ref().0.peer_addr().map_err(|_| Failure::AddressUnreachable)?.ip();
    let answer = tokio::time::timeout(Duration::from_secs(6), async {
        let ask = br#"{"version":1,"type":"locate","payload":{}}"#;
        stream.write_u32(ask.len() as u32).await.ok()?;
        stream.write_all(ask).await.ok()?;
        stream.flush().await.ok()?;
        let length = stream.read_u32().await.ok()? as usize;
        if !(1..=MAX_PAYLOAD).contains(&length) {
            return None;
        }
        let mut body = vec![0; length];
        stream.read_exact(&mut body).await.ok()?;
        serde_json::from_slice::<serde_json::Value>(&body).ok()
    })
    .await
    .ok()
    .flatten()
    // The Host closes without an answer while remote access is off.
    .ok_or(Failure::NoAnswer)?;
    match answer["type"].as_str() {
        Some("location") => {}
        Some("error") => return Err(Failure::OldHost),
        _ => return Err(Failure::NoAnswer),
    }
    let location = &answer["payload"];
    let Some(key) = location["key"].as_str() else {
        return Err(Failure::NoEndpoint);
    };
    let key: EndpointId = key.parse().map_err(|_| Failure::NoAnswer)?;
    let reported = location["port"].as_u64().and_then(|p| u16::try_from(p).ok()).unwrap_or(port);
    // `Bytes` borrows its text, which a parsed value cannot lend.
    let pass = location.get("pass").and_then(|p| serde_json::from_str(&p.to_string()).ok());
    let mut addr = EndpointAddr::new(key).with_ip_addr(SocketAddr::new(ip, reported));
    if port != reported {
        addr = addr.with_ip_addr(SocketAddr::new(ip, port));
    }
    Ok(Found { addr, entry: pass.map(Entry::Pass), wait: DIAL_ADDRESS, udp: Some(reported) })
}

async fn write(stream: &mut SendStream, message: &Message) -> Option<()> {
    stream.write_all(&message.frame().ok()?).await.ok()
}

async fn read(stream: &mut RecvStream) -> Option<Message> {
    let length = stream.read_u32().await.ok()? as usize;
    if !(1..=MAX_PAYLOAD).contains(&length) {
        return None;
    }
    let mut frame = Zeroizing::new(vec![0; 4 + length]);
    frame[..4].copy_from_slice(&(length as u32).to_be_bytes());
    AsyncReadExt::read_exact(stream, &mut frame[4..]).await.ok()?;
    Message::decode(&frame).ok()
}

#[cfg(test)]
pub(crate) mod tests;
