//! The client side of the one-time code exchange, see "One-time code exchange"
//! in `protocol/schema.md`. `deskpane_code` holds the cryptography.
use std::{net::SocketAddr, sync::Arc, time::Duration};

use deskpane_code::{Attempt, Client, Code, Connection as Bound, EXPORTER_LABEL, Number, Purpose};
use deskpane_i18n as tr;
use deskpane_iroh::{
    Connection, Endpoint, EndpointAddr, EndpointId, EndpointTicket, PREFIX, RelayMode, SecretKey,
    iroh::endpoint::{ConnectError, ConnectingError, ConnectionError, TransportErrorCode},
    parse_ticket,
};
use deskpane_protocol::code::{Bytes, Entry, Kind, MAX_PAYLOAD, Message, Reason};
use sha2::{Digest, Sha256};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    time::Instant,
};
use zeroize::Zeroizing;

use super::{
    BoxedHostStream, IrohTransport, TlsTcpTransport, TransportError, TransportTarget,
    directory::{Directory, Lookup},
    iroh::SharedEndpoint,
};
use crate::model::{
    pending::{Pending, PendingStore, Place},
    store::{PairedHostRecord, VISIT},
};

const ALPN: &[u8] = b"deskpane/code/1";
/// TLS alert 120. A Host without this protocol ends the handshake with it.
const NO_APPLICATION_PROTOCOL: u8 = 120;
const EXCHANGE: Duration = Duration::from_secs(30);
const DIAL: Duration = Duration::from_secs(12);
/// A network that lets only TCP through never answers over UDP. After this
/// time an address is asked over TLS instead. It includes everything that this
/// computer does before: listing its networks, opening sockets and dialing.
const DIRECT: Duration = Duration::from_secs(3);
/// How long to wait for the Host's refusal of a visit without a picture.
const REFUSAL: Duration = Duration::from_secs(5);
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
    pub place: Place,
    /// The key of the attempt, or `None` for the device key that it proved.
    pub key: Option<SecretKey>,
}

impl From<Pending> for Unconfirmed {
    fn from(entry: Pending) -> Self {
        Self {
            attempt: entry.attempt,
            purpose: Purpose::LongTerm,
            place: entry.place,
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
    /// The code is right, but a visitor needs a picture, and only TCP works.
    /// The Host has refused, so the code can still be used.
    DirectRequired,
    /// The same, but the Host did not say what became of the code.
    DirectUnclear,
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
            Self::DirectRequired => "DirectRequired",
            Self::DirectUnclear => "DirectUnclear",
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
    /// A port that swallows everything, as a network without UDP does.
    #[cfg(test)]
    pub silent_udp: Option<u16>,
    /// Instead of `DIRECT`. Many tests at once can keep a Host on the same
    /// computer busy for longer.
    #[cfg(test)]
    pub direct: Duration,
    #[cfg(test)]
    pub(super) bind: super::iroh::Bind,
    /// Instead of `tcp_in_lan`.
    #[cfg(test)]
    scan: fn(SocketAddr, SocketAddr) -> bool,
    /// Finds a path over QUIC to be local after this time, instead of skipping
    /// that check on a loopback address.
    #[cfg(test)]
    slow_path: Option<Duration>,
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

impl Stop {
    /// What the user hears after asking for the result of `lost`.
    fn failure(self, lost: &Unconfirmed) -> Failure {
        match self {
            Self::Early(failure) | Self::Refused(failure) => failure,
            Self::Lost => Failure::Unfinished(Box::new(lost.clone())),
        }
    }
}

struct Found {
    addr: EndpointAddr,
    entry: Option<Entry>,
    /// The port that a manual address reported, and when it has to answer.
    udp: Option<(u16, Instant)>,
}

/// A connection over QUIC on which nothing about the code was sent yet.
struct Direct {
    key: SecretKey,
    visit: IrohTransport,
    endpoint: Arc<SharedEndpoint>,
    connection: Connection,
    stream: BoxedHostStream,
    bound: Bound,
    place: Place,
    entry: Option<Entry>,
}

/// The TLS connection to an address that the user entered. It stays open while
/// the client tries QUIC.
struct Located {
    stream: tokio_rustls::client::TlsStream<tokio::net::TcpStream>,
    place: Place,
    /// The local and the remote address.
    ends: (SocketAddr, SocketAddr),
    pass: Option<Bytes<32>>,
    /// The key and the addresses, unless the Host has no QUIC.
    quic: Option<(EndpointAddr, u16)>,
}

/// One connection for one exchange.
struct Line<'a> {
    stream: BoxedHostStream,
    bound: Bound,
    /// Only TCP works. Then the finish has to prove the device.
    tls: bool,
    place: &'a Place,
    code: &'a str,
    name: &'a str,
}

/// How an exchange begins.
struct Start {
    entry: Option<Entry>,
    /// The attempt to repeat.
    retry: Option<(Purpose, Attempt)>,
}

impl Codes {
    pub fn new(device: IrohTransport, directory: Arc<Directory>, pending: Arc<PendingStore>) -> Self {
        Self {
            device,
            directory,
            pending,
            #[cfg(test)]
            cut: None,
            #[cfg(test)]
            silent_udp: None,
            #[cfg(test)]
            direct: Duration::from_secs(15),
            #[cfg(test)]
            bind: Default::default(),
            #[cfg(test)]
            scan: deskpane_iroh::approval::tcp_in_lan,
            #[cfg(test)]
            slow_path: None,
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
        let Way::Address { host, port } = &way else {
            let found = self.find(&way).await?;
            let direct = self.open(&way, found).await?;
            return self.over_quic(&way, direct, code, name).await;
        };
        let mut located = locate(host, *port, None).await?;
        let end = self.direct_end();
        let admitted = self.admitted(&located, end);
        let Some((addr, udp)) = located.quic.take() else {
            return self.over_tls(located, admitted.await, Failure::NoEndpoint, code, name).await;
        };
        #[cfg(test)]
        let (addr, udp) = match self.silent_udp {
            Some(port) => {
                (EndpointAddr::new(addr.id).with_ip_addr(([127, 0, 0, 1], port).into()), port)
            }
            None => (addr, udp),
        };
        let entry = located.pass().map(Entry::Pass);
        match self.open(&way, Found { addr, entry, udp: Some((udp, end)) }).await {
            Ok(direct) => self.over_quic(&way, direct, code, name).await,
            // The Host has refused.
            Err(Failure::OldHost) => Err(Failure::OldHost),
            // Nothing has used the pass yet.
            Err(failure) => self.over_tls(located, admitted.await, failure, code, name).await,
        }
    }

    /// When an address that was found now has to answer over QUIC.
    fn direct_end(&self) -> Instant {
        #[cfg(not(test))]
        let wait = DIRECT;
        #[cfg(test)]
        let wait = self.direct;
        Instant::now() + wait
    }

    /// Whether the Host takes an exchange over this TCP connection. It does so
    /// for its own pass. Otherwise it asks whether the connection is in the
    /// LAN, and so does this, from now on and until `end`. That can take
    /// seconds on some Windows computers, so it has a thread of its own.
    fn admitted(&self, located: &Located, end: Instant) -> impl Future<Output = bool> + use<> {
        #[cfg(not(test))]
        let scan = deskpane_iroh::approval::tcp_in_lan;
        #[cfg(test)]
        let scan = self.scan;
        let (local, peer) = located.ends;
        let found = located
            .pass
            .is_none()
            .then(|| tokio::task::spawn_blocking(move || scan(local, peer)));
        async move {
            match found {
                None => true,
                Some(found) => matches!(tokio::time::timeout_at(end, found).await, Ok(Ok(true))),
            }
        }
    }

    /// Everything up to the first message of an exchange over QUIC.
    async fn open(&self, way: &Way, found: Found) -> Result<Direct, Failure> {
        let udp = found.udp;
        let work = self.connect(way, found);
        let result = match udp {
            None => work.await,
            Some((_, end)) => {
                tokio::time::timeout_at(end, work).await.unwrap_or(Err(Failure::NoAnswer))
            }
        };
        let (direct, lan) = result.map_err(|failure| match (failure, udp) {
            (Failure::NoAnswer, Some((port, _))) => Failure::UdpSilent(port),
            (failure, _) => failure,
        })?;
        // The Host admits an exchange without number or pass only on a path
        // that both sides know to be local. It would call the code wrong.
        if lan && direct.entry.is_none() {
            let local = self.is_local(&direct.connection);
            let local = match udp {
                None => local.await,
                Some((_, end)) => tokio::time::timeout_at(end, local).await.unwrap_or(false),
            };
            if !local {
                return Err(match way {
                    Way::Address { .. } => Failure::Busy,
                    _ => Failure::Other(tr::lan_direct_unverifiable().into()),
                });
            }
        }
        Ok(direct)
    }

    async fn is_local(&self, connection: &Connection) -> bool {
        #[cfg(test)]
        if let Some(wait) = self.slow_path {
            tokio::time::sleep(wait).await;
            return true;
        }
        deskpane_iroh::loopback_only() || is_local(connection).await
    }

    /// The flag tells whether the endpoint is limited to the LAN.
    async fn connect(&self, way: &Way, found: Found) -> Result<(Direct, bool), Failure> {
        let Found { mut addr, entry, .. } = found;
        let key = SecretKey::generate();
        let visit = IrohTransport::visit(key.clone());
        #[cfg(test)]
        let visit = visit.binding(self.bind);
        let (endpoint, lan) = reach(way, &visit, &mut addr).await?;
        // A Host without a free pass is busy. From here it would refuse.
        if matches!(way, Way::Address { .. }) && !lan && entry.is_none() {
            return Err(Failure::Busy);
        }
        let place = Place::Quic(format!("{PREFIX}{}", EndpointTicket::new(addr.clone())));
        let connection = dial(&endpoint.0, addr, DIAL).await.inspect_err(|failure| {
            if matches!((way, failure), (Way::Number(_), Failure::NoAnswer)) {
                self.directory.forget_number();
            }
        })?;
        let (stream, bound) =
            quic_stream(&connection, key.public()).await.ok_or(Failure::NoAnswer)?;
        Ok((Direct { key, visit, endpoint, connection, stream, bound, place, entry }, lan))
    }

    async fn over_quic(
        &self,
        way: &Way,
        direct: Direct,
        code: &str,
        name: &str,
    ) -> Result<Granted, Failure> {
        let Direct { key, visit, endpoint, connection, stream, bound, place, entry } = direct;
        let line = Line { stream, bound, tls: false, place: &place, code, name };
        let mut proven = None;
        let result = self.exchange(line, Start { entry, retry: None }, &mut proven).await;
        connection.close(0u32.into(), b"done");
        // The number may belong to another Host by now.
        if matches!((way, &result), (Way::Number(_), Err(Stop::Early(Failure::NotAdmitted)))) {
            self.directory.forget_number();
        }
        let (lost, message) =
            self.settle(result, proven, place, Some(key), Some(&endpoint), code, name).await?;
        let visit = (lost.purpose == Purpose::Temporary).then(|| visit.keeping(endpoint));
        self.granted(&lost, message, visit).await
    }

    /// The same exchange on the connection that is already open. `silent` is
    /// what to say if the Host is too old for it.
    async fn over_tls(
        &self,
        located: Located,
        admitted: bool,
        silent: Failure,
        code: &str,
        name: &str,
    ) -> Result<Granted, Failure> {
        // An older Host without QUIC gives no pass either.
        if !admitted {
            return Err(silent);
        }
        let place = located.place.clone();
        let start = Start { entry: located.pass().map(Entry::Pass), retry: None };
        let Some(line) = located.line(&place, code, name) else {
            return Err(silent);
        };
        let mut proven = None;
        match self.exchange(line, start, &mut proven).await {
            Err(Stop::Early(Failure::NoAnswer)) => Err(silent),
            result => {
                let (lost, message) =
                    self.settle(result, proven, place, None, None, code, name).await?;
                self.granted(&lost, message, None).await
            }
        }
    }

    /// The end of a new attempt. After a lost answer the app can ask again,
    /// because it still has the code and the fresh key.
    async fn settle(
        &self,
        result: Result<Message, Stop>,
        proven: Option<(Attempt, Purpose)>,
        place: Place,
        key: Option<SecretKey>,
        endpoint: Option<&SharedEndpoint>,
        code: &str,
        name: &str,
    ) -> Result<(Unconfirmed, Message), Failure> {
        let (attempt, purpose) = match (&result, proven) {
            (Err(Stop::Early(_)), _) | (_, None) => ([0; 16], Purpose::Temporary),
            (_, Some(proven)) => proven,
        };
        let lost = Unconfirmed { attempt, purpose, place, key };
        match result {
            Ok(message) => return Ok((lost, message)),
            Err(Stop::Early(failure)) => return Err(failure),
            Err(Stop::Refused(failure)) => {
                self.forget(&attempt).await;
                return Err(failure);
            }
            Err(Stop::Lost) => {}
        }
        #[cfg(test)]
        if !matches!(self.cut, None | Some(Cut::LostResult)) {
            return Err(Failure::Unfinished(Box::new(lost)));
        }
        for wait in REPEAT {
            tokio::time::sleep(Duration::from_secs(wait)).await;
            match self.again(&lost, endpoint, code, name).await {
                Ok(message) => return Ok((lost, message)),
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
        let Some(addr) = quic_addr(&lost.place) else {
            let result = self.again(lost, None, code, name).await;
            let result = result.map_err(|stop| stop.failure(lost))?;
            return self.granted(lost, result, None).await;
        };
        let visit = lost.key.clone().map(IrohTransport::visit);
        let transport = visit.as_ref().unwrap_or(&self.device);
        let endpoint = transport.endpoint(&addr).await.map_err(Failure::Other)?;
        let result = self.again(lost, Some(&endpoint), code, name).await;
        let result = result.map_err(|stop| stop.failure(lost))?;
        let visit = visit.filter(|_| lost.purpose == Purpose::Temporary);
        let visit = visit.map(|visit| visit.keeping(endpoint));
        self.granted(lost, result, visit).await
    }

    /// Asks once for the result of an earlier attempt. This never becomes a
    /// new attempt, and only a final answer deletes the pending entry.
    async fn again(
        &self,
        lost: &Unconfirmed,
        endpoint: Option<&SharedEndpoint>,
        code: &str,
        name: &str,
    ) -> Result<Message, Stop> {
        let retry = Some((lost.purpose, lost.attempt));
        let result = match &lost.place {
            Place::Quic(_) => {
                let addr = quic_addr(&lost.place).ok_or(Stop::Refused(Failure::RetryUnknown))?;
                let endpoint = endpoint.ok_or(Stop::Early(Failure::NoAnswer))?;
                let connection = dial(&endpoint.0, addr, DIAL).await.map_err(Stop::Early)?;
                let me = endpoint.0.id();
                let (stream, bound) =
                    quic_stream(&connection, me).await.ok_or(Stop::Early(Failure::NoAnswer))?;
                let line = Line { stream, bound, tls: false, place: &lost.place, code, name };
                let result = self.exchange(line, Start { entry: None, retry }, &mut None).await;
                connection.close(0u32.into(), b"done");
                result
            }
            // Here too the Host wants to see where the client is. So this gets
            // a new pass, but only from the Host that proved the code before.
            Place::Tls { host, port, certificate } => {
                let located = locate(host, *port, Some(certificate)).await;
                let located = located.map_err(Stop::Early)?;
                if !self.admitted(&located, Instant::now() + DIRECT).await {
                    return Err(Stop::Early(Failure::Busy));
                }
                let entry = located.pass().map(Entry::Pass);
                let line = located.line(&lost.place, code, name).ok_or(Stop::Early(Failure::NoAnswer))?;
                self.exchange(line, Start { entry, retry }, &mut None).await
            }
        };
        if matches!(result, Err(Stop::Refused(_))) {
            self.forget(&lost.attempt).await;
        }
        result
    }

    async fn granted(
        &self,
        lost: &Unconfirmed,
        result: Message,
        visit: Option<IrohTransport>,
    ) -> Result<Granted, Failure> {
        let device = match lost.place {
            Place::Quic(_) => None,
            Place::Tls { .. } => {
                let key = self.device.secret().await.map_err(Failure::Other)?;
                Some(deskpane_code::tls_device_id(&key.public()))
            }
        };
        Ok(granted(lost, result, visit, device))
    }

    async fn forget(&self, attempt: &Attempt) {
        let (store, attempt) = (self.pending.clone(), *attempt);
        // Network workers must not wait for the disk.
        let removed = tokio::task::spawn_blocking(move || store.remove(&attempt)).await;
        if let Ok(Err(err)) = removed {
            tracing::warn!(kind = ?err.kind(), "could not delete a pairing attempt");
        }
    }

    /// `proven` is set as soon as the Host has proven that it knows the code
    /// and the client is about to answer.
    async fn exchange(
        &self,
        line: Line<'_>,
        start: Start,
        proven: &mut Option<(Attempt, Purpose)>,
    ) -> Result<Message, Stop> {
        let mut late = Stop::Early(Failure::NoAnswer);
        let work = self.messages(line, start, proven, &mut late);
        match tokio::time::timeout(EXCHANGE, work).await {
            Ok(result) => result,
            Err(_) => Err(late),
        }
    }

    async fn messages(
        &self,
        line: Line<'_>,
        start: Start,
        proven: &mut Option<(Attempt, Purpose)>,
        late: &mut Stop,
    ) -> Result<Message, Stop> {
        // `late` is what it means if the time is over at this point.
        let early = |failure| Stop::Early(failure);
        let Line { mut stream, bound, tls, place, code, name } = line;
        // Only now is it known whether the Host understands this exchange.
        if is_old_code(code) {
            return Err(early(Failure::OldCode));
        }
        let code = Code::parse(code).map_err(|_| early(Failure::WrongCode))?;
        let Start { entry, retry } = start;
        let (client, message) = match retry {
            None => Client::start(bound, code, entry),
            Some((purpose, attempt)) => Client::retry_with(bound, code, purpose, attempt, entry),
        }
        .map_err(|_| early(Failure::NoAnswer))?;
        let retry = retry.is_some();
        write(&mut stream, &message).await.ok_or(early(Failure::NoAnswer))?;
        let reply = read(&mut stream).await.ok_or(early(Failure::NoAnswer))?;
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
        if tls && purpose == Purpose::Temporary {
            // The Host can only refuse this. It hears that the code was right,
            // so that the attempt does not count. Without its answer nobody
            // knows whether it heard that.
            *late = early(Failure::DirectUnclear);
            let finish = verified.finish(name.to_owned(), Kind::App, None).ok();
            let refusal = tokio::time::timeout(REFUSAL, async {
                write(&mut stream, &finish?).await?;
                read(&mut stream).await
            });
            return Err(early(match refusal.await {
                Ok(Some(Message::CodeError { reason: Reason::DirectRequired })) => {
                    Failure::DirectRequired
                }
                Ok(Some(Message::CodeError { reason: Reason::CodeUsed })) => Failure::CodeUsed,
                _ => Failure::DirectUnclear,
            }));
        }
        // The Host knows the code, so nothing is wrong with the way to it.
        *late = early(Failure::Other(tr::pairing_save_failed().into()));
        let mut device = None;
        if purpose == Purpose::LongTerm && (tls || !retry) {
            device = Some(self.device.secret().await.map_err(|e| early(Failure::Other(e)))?);
        }
        if purpose == Purpose::LongTerm && !retry {
            // Without this entry a restart could not ask for the result.
            let store = self.pending.clone();
            let entry = Pending::new(attempt, place.clone());
            tokio::task::spawn_blocking(move || store.add(entry))
                .await
                .ok()
                .and_then(Result::ok)
                .ok_or_else(|| early(Failure::Other(tr::pairing_save_failed().into())))?;
        }
        *proven = Some((attempt, purpose));
        *late = Stop::Lost;
        let finish = verified
            .finish(name.to_owned(), Kind::App, device.as_ref())
            .map_err(|_| Stop::Refused(Failure::NoAnswer))?;
        #[cfg(test)]
        if self.cut == Some(Cut::BeforeFinish) {
            return Err(Stop::Lost);
        }
        write(&mut stream, &finish).await.ok_or(Stop::Lost)?;
        let result = read(&mut stream).await.ok_or(Stop::Lost)?;
        #[cfg(test)]
        if !retry && self.cut.is_some() {
            return Err(Stop::Lost);
        }
        match result {
            Message::CodeResult { .. } => Ok(result),
            // Busy answers a retry before its result is known to be gone.
            Message::CodeError { reason: Reason::Busy } if retry => Err(early(Failure::Busy)),
            Message::CodeError { reason } => Err(Stop::Refused(match reason {
                Reason::Refused | Reason::DirectRequired => Failure::NotCompleted,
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
                    udp: None,
                }),
                Lookup::NotFound => Err(Failure::NumberUnknown),
                Lookup::Limited(_) | Lookup::Unavailable => Err(Failure::DirectoryUnavailable),
            },
            Way::Nearby(address) => {
                let ticket = address.strip_prefix(PREFIX).unwrap_or(address);
                let mut addr = parse_ticket(ticket).map_err(|_| Failure::NoAnswer)?;
                addr.addrs.retain(|a| a.is_ip());
                Ok(Found { addr, entry: None, udp: None })
            }
            Way::Address { .. } => unreachable!("an address is asked over TLS first"),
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

fn granted(
    lost: &Unconfirmed,
    result: Message,
    visit: Option<IrohTransport>,
    client_id: Option<String>,
) -> Granted {
    let Message::CodeResult { host_name, token, .. } = result else {
        unreachable!("only a result ends an exchange well")
    };
    let id = lost.place.identity().expect("the place was built from what was proven");
    // The connection proved this identity. The name and the token come from
    // its owner, and so would another ID.
    let (host_id, address, port, cert_fingerprint) = match &lost.place {
        Place::Tls { host, port, certificate } => (id, host.clone(), *port, certificate.clone()),
        Place::Quic(address) => {
            let host_id = match visit {
                // Two visits at one Host have different keys and tokens.
                Some(_) => format!("{VISIT}{id}-{:032x}", u128::from_be_bytes(lost.attempt)),
                None => format!("{PREFIX}{id}"),
            };
            (host_id, address.clone(), 0, id)
        }
    };
    Granted {
        attempt: lost.attempt,
        record: PairedHostRecord {
            host_id,
            host_name,
            address,
            port,
            cert_fingerprint,
            auth_token: token.0.clone(),
            clipboard_enabled: visit.is_none(),
            selected_display_id: None,
            client_id,
        },
        visit,
    }
}

fn quic_addr(place: &Place) -> Option<EndpointAddr> {
    let Place::Quic(address) = place else { return None };
    parse_ticket(address.strip_prefix(PREFIX)?).ok()
}

/// Opens the stream for an exchange. The Host sees nothing of it yet.
async fn quic_stream(connection: &Connection, me: EndpointId) -> Option<(BoxedHostStream, Bound)> {
    let mut exporter = Bytes([0; 32]);
    connection.export_keying_material(&mut exporter.0, EXPORTER_LABEL, b"").ok()?;
    let bound = Bound::new(connection.remote_id(), me, exporter);
    let (send, recv) = tokio::time::timeout(EXCHANGE, connection.open_bi()).await.ok()?.ok()?;
    Some((Box::new(tokio::io::join(recv, send)), bound))
}

impl Located {
    /// It counts once, so only one of the two connections may use it.
    fn pass(&self) -> Option<Bytes<32>> {
        self.pass.as_ref().map(|pass| Bytes(pass.0))
    }

    /// `None` with an older version of TLS, which cannot prove enough.
    fn line<'a>(self, place: &'a Place, code: &'a str, name: &'a str) -> Option<Line<'a>> {
        let tls = self.stream.get_ref().1;
        if tls.protocol_version() != Some(rustls::ProtocolVersion::TLSv1_3) {
            return None;
        }
        let exporter = tls.export_keying_material([0; 32], EXPORTER_LABEL, Some(b"")).ok()?;
        let certificate = Sha256::digest(tls.peer_certificates()?.first()?);
        let bound = Bound::tls(certificate.into(), Bytes(exporter));
        Some(Line { stream: Box::new(self.stream), bound, tls: true, place, code, name })
    }
}

/// Whether both sides know the path to be local. Reading the network interfaces
/// can block, so this has a thread of its own.
async fn is_local(connection: &Connection) -> bool {
    let (runtime, connection) = (tokio::runtime::Handle::current(), connection.clone());
    let wait = move || runtime.block_on(deskpane_iroh::approval::wait_lan(&connection)).is_ok();
    tokio::task::spawn_blocking(wait).await.unwrap_or(false)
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
/// exchange proves the key or the certificate, and only the address of this
/// connection is used. `certificate` is known if the Host proved it before.
async fn locate(host: &str, port: u16, certificate: Option<&String>) -> Result<Located, Failure> {
    let target = TransportTarget::new(host, port, certificate.cloned());
    let (mut stream, certificate) =
        TlsTcpTransport::open(&target).await.map_err(|err| match err {
            TransportError::Config(reason) => Failure::Other(reason),
            TransportError::FingerprintMismatch { .. } => {
                Failure::Other(tr::host_identity_changed().into())
            }
            _ => Failure::AddressUnreachable,
        })?;
    let tcp = stream.get_ref().0;
    let ends = tcp.local_addr().and_then(|local| Ok((local, tcp.peer_addr()?)));
    let (local, peer) = ends.map_err(|_| Failure::AddressUnreachable)?;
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
    let quic = match location["key"].as_str() {
        None => None,
        Some(key) => {
            let key: EndpointId = key.parse().map_err(|_| Failure::NoAnswer)?;
            let reported = location["port"].as_u64().and_then(|p| u16::try_from(p).ok());
            let reported = reported.unwrap_or(port);
            let mut addr = EndpointAddr::new(key).with_ip_addr(SocketAddr::new(peer.ip(), reported));
            if port != reported {
                addr = addr.with_ip_addr(SocketAddr::new(peer.ip(), port));
            }
            Some((addr, reported))
        }
    };
    // `Bytes` borrows its text, which a parsed value cannot lend.
    let pass = location.get("pass").and_then(|p| serde_json::from_str(&p.to_string()).ok());
    Ok(Located {
        stream,
        place: Place::Tls { host: host.into(), port, certificate },
        ends: (local, peer),
        pass,
        quic,
    })
}

async fn write(stream: &mut (impl AsyncWrite + Unpin), message: &Message) -> Option<()> {
    stream.write_all(&message.frame().ok()?).await.ok()?;
    stream.flush().await.ok()
}

async fn read(stream: &mut (impl AsyncRead + Unpin)) -> Option<Message> {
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
