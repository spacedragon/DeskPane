//! The QUIC code stream has its own small frame limit and no control messages.
use crate::{
    config::{now_unix_secs, PairedClient},
    directory::now,
    pairing::PairingCodes,
    policy::{Credential, Withdrawal},
    session::HostRuntime,
};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD as BASE64, Engine};
use deskpane_code::{Connection, Purpose, Request};
use deskpane_host_core::{Error, Id, Key, Outcome, Start, Token};
use deskpane_iroh::{EndpointId, PREFIX};
use deskpane_protocol::code::{Bytes, Kind, Message, Reason, MAX_PAYLOAD};
use std::{sync::Arc, time::Duration};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use zeroize::Zeroizing;

pub(crate) mod tls;

pub const ALPN: &[u8] = b"deskpane/code/1";

pub fn key(id: &str) -> Key {
    use sha2::{Digest, Sha256};
    id.strip_prefix(PREFIX)
        .and_then(|s| s.parse::<EndpointId>().ok())
        .map(|k| *k.as_bytes())
        .unwrap_or_else(|| Sha256::digest(id.as_bytes()).into())
}

/// The reported name is a label, never an authorization input. Disambiguate
/// only identical visible labels within the relevant list.
pub fn display_name(c: &PairedClient, peers: &[PairedClient]) -> String {
    distinguish(c, peers, |v| crate::local::label(&deskpane_protocol::code::clean_name(&v.client_name)))
}

pub(crate) fn distinguish(c: &PairedClient, peers: &[PairedClient], visible: impl Fn(&PairedClient) -> String) -> String {
    let name = visible(c);
    if peers.iter().any(|p| p.client_id != c.client_id && visible(p) == name) {
        let suffix = key(&c.client_id);
        return format!(
            "{} · {:02x}{:02x}{:02x}{:02x}",
            name.chars().take(37).collect::<String>(),
            suffix[0], suffix[1], suffix[2], suffix[3]
        );
    }
    name
}

impl PairingCodes {
    pub fn stop(&self, id: Option<Id>) {
        if let Some((_, stop, _)) = self.live.as_ref().filter(|(live, ..)| Some(*live) == id) {
            stop.send_replace(());
        }
    }
    pub fn change(&mut self, key: Key, paired: bool) -> bool {
        match self.host.pairing_changed(key, paired) {
            Ok(id) => {
                if !paired && id.is_some() {
                    self.revoked_desktop = id;
                }
                self.stop(id);
                true
            }
            Err(_) => false,
        }
    }
}

async fn read(stream: &mut (impl AsyncRead + Unpin)) -> Result<Message, Reason> {
    let n = stream.read_u32().await.map_err(|_| Reason::Refused)? as usize;
    if !(1..=MAX_PAYLOAD).contains(&n) {
        return Err(Reason::Refused);
    }
    let mut buf = Zeroizing::new(vec![0; 4 + n]);
    buf[..4].copy_from_slice(&(n as u32).to_be_bytes());
    stream
        .read_exact(&mut buf[4..])
        .await
        .map_err(|_| Reason::Refused)?;
    Message::decode(&buf).map_err(|_| Reason::Refused)
}
async fn write(stream: &mut (impl AsyncWrite + Unpin), msg: Message) -> Result<(), Reason> {
    let bytes = msg.frame().map_err(|_| Reason::Refused)?;
    stream
        .write_all(&bytes)
        .await
        .map_err(|_| Reason::Refused)?;
    // TLS may still hold a part of it.
    stream.flush().await.map_err(|_| Reason::Refused)
}
fn reason(e: Error) -> Reason {
    match e {
        Error::Used => Reason::CodeUsed,
        Error::RetryUnknown => Reason::RetryUnknown,
        Error::DirectRequired => Reason::DirectRequired,
        Error::Busy | Error::Full => Reason::Busy,
        _ => Reason::Refused,
    }
}
/// How long a verified retry waits until its device is settled. The exchange
/// has 30 seconds in all. A client keeps its record after `Busy`, but deletes
/// it after `Refused`.
const SETTLING: Duration = Duration::from_secs(10);

pub async fn serve<S: AsyncRead + AsyncWrite + Unpin>(
    s: &mut S,
    rt: Arc<HostRuntime>,
    conn: &deskpane_iroh::Connection,
) {
    let _ = tokio::time::timeout(Duration::from_secs(30), async {
        #[cfg(feature = "browser-tests")]
        let drop_result = rt.clone();
        let result = exchange(s, rt, conn)
            .await
            .unwrap_or_else(|reason| Message::CodeError { reason });
        #[cfg(feature = "browser-tests")]
        if drop_result.drop_browser_frame("result") {
            return;
        }
        let _ = write(s, result).await;
    })
    .await;
}

async fn begin_exchange(
    rt: &HostRuntime,
    request: &Request,
    waiters: &tokio::sync::Semaphore,
    verified: impl Fn() -> bool,
    wait_lan: impl std::future::Future<Output = Result<std::net::SocketAddr, &'static str>>,
) -> Result<deskpane_host_core::Exchange, Reason> {
    // Only unresolved discovery requests need a slot. No attempt is
    // charged while waiting or when the queue is full.
    if request.entry().is_none() && request.retry_key().is_none() && !verified() {
        let _permit = waiters.try_acquire().map_err(|_| Reason::Busy)?;
        wait_lan.await.map_err(|_| Reason::Refused)?;
    }
    loop {
        // The selected path can change during either wait.
        let outside = !verified();
        let start = Start::from_request(request, outside).map_err(reason)?;
        let result = {
            let mut codes = rt.codes();
            let number = codes.number;
            if codes.host.waiting_for_save(&start) {
                Err(Error::WaitForSave)
            } else {
                codes.host.begin(now(), start, number)
            }
        };
        match result {
            Err(Error::WaitForSave) => tokio::time::sleep(Duration::from_millis(25)).await,
            other => return other.map_err(reason),
        }
    }
}

async fn exchange<S: AsyncRead + AsyncWrite + Unpin>(
    s: &mut S,
    rt: Arc<HostRuntime>,
    conn: &deskpane_iroh::Connection,
) -> Result<Message, Reason> {
    let host = rt.codes().endpoint.ok_or(Reason::Refused)?.id;
    let peer = conn.remote_id();
    let mut exporter = Bytes([0; 32]);
    conn.export_keying_material(&mut exporter.0, deskpane_code::EXPORTER_LABEL, b"")
        .map_err(|_| Reason::Refused)?;
    let request = Request::parse(Connection::new(host, peer, exporter), read(s).await?)
        .map_err(|_| Reason::Refused)?;
    static WAITERS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(8);
    let x = begin_exchange(
        &rt,
        &request,
        &WAITERS,
        || deskpane_iroh::approval::verified(conn).is_some_and(|a| a.is_ipv4()),
        deskpane_iroh::approval::wait_lan(conn),
    )
    .await?;
    let (proof, reply) = if request.retry_key().is_some() {
        request.answer_retry(x.retry_credential())?
    } else {
        request
            .answer(x.credential())
            .map_err(|_| Reason::Refused)?
    };
    write(s, reply).await?;
    let finish = read(s).await?;
    #[cfg(feature = "browser-tests")]
    if rt.drop_browser_frame("finish") {
        return Err(Reason::Refused);
    }
    let admission = proof.verify(finish).ok();
    settle(&rt, x, admission, *peer.as_bytes()).await
}

/// The name under which this device is saved.
fn device_id(a: &deskpane_code::Admission) -> Option<String> {
    let id = a.identity?;
    Some(if a.over_tls() {
        deskpane_code::tls_device_id(&id)
    } else {
        deskpane_iroh::device_id(id)
    })
}

/// Admit or save after the finish. `peer` is what the exchange began with.
async fn settle(
    rt: &Arc<HostRuntime>,
    x: deskpane_host_core::Exchange,
    admission: Option<deskpane_code::Admission>,
    peer: Key,
) -> Result<Message, Reason> {
    let kind = admission.as_ref().map(|a| a.kind);
    let id = admission.as_ref().and_then(device_id);
    let identity = admission.as_ref().and_then(|a| a.device()).unwrap_or(peer);
    let mut outcome = None;
    let retry = x.retries();
    #[cfg(feature = "browser-tests")]
    if retry.is_some() && admission.is_some() && rt.drop_browser_frame("retry_busy") {
        return Err(Reason::Busy);
    }
    let mut give_up = None;
    let mut first = Some((x, admission));
    loop {
        let (next, save, busy) = {
            let mut state = rt.state.lock().await;
            let room = !rt.slots_reserved(&state, "");
            let mut codes = rt.codes();
            // Another pairing of this device is still being saved or undone.
            let device = retry
                .and_then(|attempt| codes.host.retry_device(attempt))
                .unwrap_or(identity);
            let busy = codes.writing == Some(device)
                || codes.removing.iter().any(|(_, id)| key(id) == device);
            if !state.control_enabled
                || (busy && retry.is_none())
                || state.temporary.iter().any(|c| {
                    key(&c.client_id) == identity && !codes.guests.contains(&identity)
                })
            {
                return Err(Reason::Refused);
            }
            let next = match (outcome.take(), first.take(), retry) {
                (Some(v), ..) => codes.host.admit(now(), v, room),
                // Also checks the retry, and gives its attempt back.
                (None, Some((x, a)), _) => codes.host.finish(now(), x, a, room),
                (None, None, Some(attempt)) => codes.host.granted(now(), attempt),
                (None, None, None) => return Err(Reason::Refused),
            }
            .map_err(reason)?;
            if let Outcome::Granted {
                purpose: Purpose::Temporary,
                token,
            } = &next
            {
                let guest = codes.host.guest(peer).ok_or(Reason::Refused)?;
                let id = id.clone().ok_or(Reason::Refused)?;
                if !state.temporary.iter().any(|c| c.client_id == id) {
                    let mut visitor = client(id, guest.name.clone(), token, Kind::Browser);
                    visitor.kind = kind.ok_or(Reason::Refused)?;
                    state.temporary.push(visitor);
                }
                codes.guests.insert(peer);
            }
            // Register it before anybody can stop it, or a Disconnect that
            // comes right now would miss it.
            let save = match &next {
                Outcome::Save {
                    kind, device, name, ..
                } => {
                    let id = id.clone().ok_or(Reason::Refused)?;
                    if id.starts_with(deskpane_code::TLS_PREFIX) {
                        codes.tls_ids.insert(*device, id.clone());
                    }
                    let token = Token(Zeroizing::new(rand::random()));
                    let client = client(id.clone(), name.clone(), &token, *kind);
                    let grant = rt.saves.register(
                        Withdrawal::Pairing(Credential {
                            client_id: id,
                            auth_token: client.auth_token.clone(),
                        }),
                        None,
                    );
                    Some((client, token, grant))
                }
                _ => None,
            };
            (next, save, busy)
        };
        if busy {
            let limit = SETTLING;
            #[cfg(test)]
            let limit = if rt.saves.impatient.load(std::sync::atomic::Ordering::Relaxed) {
                Duration::ZERO
            } else {
                limit
            };
            let now = tokio::time::Instant::now();
            if now >= *give_up.get_or_insert(now + limit) {
                return Err(Reason::Busy);
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
            continue;
        }
        #[cfg(test)]
        if save.is_some() {
            let claimed = rt.saves.claimed.lock().unwrap().take();
            if let Some(claimed) = claimed {
                claimed();
            }
        }
        let token = match next {
            Outcome::Wait(v) => {
                outcome = Some(v);
                tokio::time::sleep(Duration::from_millis(25)).await;
                continue;
            }
            Outcome::Granted { token, .. } => token,
            Outcome::Save { guard, device, .. } => {
                let (client, token, grant) = save.ok_or(Reason::Refused)?;
                let host = rt.clone();
                let saved = token.clone();
                tokio::spawn(async move {
                    let mut pending = Some((guard, saved));
                    let result = host.pair_inner(client, None, grant, &mut pending).await;
                    if let Some((guard, _)) = pending {
                        let mut codes = host.codes();
                        codes.before_save.remove(&device);
                        let _ = codes.host.saved(now(), guard, None);
                    }
                    matches!(result, Ok(crate::policy::PairOutcome::Saved))
                })
                .await
                .ok()
                .filter(|ok| *ok)
                .ok_or(Reason::Refused)?;
                token
            }
            Outcome::Withdraw { .. } => return Err(Reason::Refused),
        };
        let state = rt.state.lock().await;
        return Ok(Message::CodeResult {
            host_id: state.host_id.clone(),
            host_name: deskpane_protocol::code::clean_name(&state.host_name),
            token: deskpane_protocol::code::Token(BASE64.encode(token.0.as_slice())),
        });
    }
}
fn client(client_id: String, client_name: String, token: &Token, kind: Kind) -> PairedClient {
    let app = kind == Kind::App;
    PairedClient {
        kind,
        client_id,
        client_name,
        auth_token: BASE64.encode(token.0.as_slice()),
        clipboard_enabled: false,
        gamepad_enabled: app,
        terminal_enabled: app,
        file_transfer_enabled: app,
        gamepad_revision: 0,
        paired_at_unix: now_unix_secs(),
    }
}

#[derive(Default, serde::Deserialize)]
#[serde(default)]
pub struct Intent {
    automatic: bool,
    take_over: bool,
    pub capabilities: Features,
}
#[derive(Default, serde::Deserialize)]
#[serde(default)]
pub struct Features {
    pub guest_takeover: bool,
}

pub async fn write_json(
    s: &mut (impl AsyncWrite + Unpin),
    value: serde_json::Value,
) -> std::io::Result<()> {
    let data = serde_json::to_vec(&value)?;
    s.write_u32(data.len() as u32).await?;
    s.write_all(&data).await
}

// Keep optional Hello extensions local to the host until the clients adopt them.
pub async fn initial<S: AsyncRead + AsyncWrite + Unpin>(
    s: &mut S,
    rt: &HostRuntime,
    ip: Option<std::net::IpAddr>,
    peer: Option<EndpointId>,
) -> Result<Option<(deskpane_protocol::WireMessage, Intent)>, deskpane_protocol::FrameError> {
    use deskpane_protocol::{FrameError, MAX_FRAME_BYTES};
    use serde_json::json;
    let n = match s.read_u32().await {
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        r => r? as usize,
    };
    if n == 0 {
        return Err(FrameError::EmptyFrame);
    }
    if n > MAX_FRAME_BYTES {
        return Err(FrameError::PayloadTooLarge {
            size: n,
            max: MAX_FRAME_BYTES,
        });
    }
    let mut data = Zeroizing::new(vec![0; n]);
    s.read_exact(&mut data).await?;
    let raw: serde_json::Value = serde_json::from_slice(&data)?;
    if raw["version"] == 1 && raw["type"] == "unpair_browser" {
        // The authenticated QUIC endpoint is the only possible target.
        // Bind removal to this exact token, even across a concurrent re-pair.
        let Some((peer, token)) = peer.zip(raw["payload"]["auth_token"].as_str()) else {
            return Ok(None);
        };
        let id = deskpane_iroh::device_id(peer);
        let removal = {
            let mut state = rt.state.lock().await;
            let Some(client) = state.paired_clients.iter().find(|c|
                c.client_id == id && c.kind == Kind::Browser
                    && crate::pairing::constant_time_eq(c.auth_token.as_bytes(), token.as_bytes())
            ) else {
                return Ok(None);
            };
            let credential = Credential { client_id: id, auth_token: client.auth_token.clone() };
            rt.withdraw(&mut state, Withdrawal::Pairing(credential))
        };
        if rt.persist(removal).await.is_ok() {
            write_json(s, json!({"version":1,"type":"browser_unpaired","payload":{}})).await?;
        }
        return Ok(None);
    }
    if let Some(ip) =
        ip.filter(|_| raw["version"] == 1 && raw["type"] == "locate" && raw["payload"] == json!({}))
    {
        let location = {
            let state = rt.state.lock().await;
            if !state.control_enabled {
                return Ok(None);
            }
            let mut codes = rt.codes();
            let at = std::time::Instant::now();
            codes.locates.retain(|_, times| {
                times.retain(|t| at.duration_since(*t) < Duration::from_secs(60));
                !times.is_empty()
            });
            if codes.locates.len() >= 1024 && !codes.locates.contains_key(&ip) {
                return Ok(None);
            }
            let times = codes.locates.entry(ip).or_default();
            if times.len() >= 20 {
                return Ok(None);
            }
            times.push_back(at);
            let mut loc = json!({});
            if let Some((id, port)) = codes.endpoint.and_then(|ep| ep.location(ip)) {
                loc = json!({"key":id.to_string(),"port":port});
            }
            // Without QUIC the client goes on over this connection.
            if let Ok(pass) = codes.host.issue_pass(now()) {
                loc["pass"] = json!(Bytes(pass))
            }
            loc
        };
        write_json(s, json!({"version":1,"type":"location","payload":location})).await?;
        s.flush().await?;
        tls::located();
        return Ok(None);
    }
    let msg: deskpane_protocol::WireMessage = serde_json::from_slice(&data)?;
    msg.validate().map_err(FrameError::Validation)?;
    let intent = if raw["type"] == "hello" {
        serde_json::from_value(raw["payload"].clone())?
    } else {
        Intent::default()
    };
    Ok(Some((msg, intent)))
}

use deskpane_host_core::Open;
use deskpane_protocol::Hello;
use tokio::sync::watch;

struct Reservation<'a>(&'a HostRuntime, Option<Id>);
impl Drop for Reservation<'_> {
    fn drop(&mut self) {
        if let Some(id) = self.1 {
            let mut codes = self.0.codes();
            codes.host.closed(now(), id);
            if codes.reservation == Some(id) {
                codes.reservation = None
            }
        }
    }
}

pub enum Refusal {
    Paused,
    Busy,
    Guest(String),
    Taken,
    Denied,
}
pub async fn acquire(
    rt: &HostRuntime,
    hello: &Hello,
    intent: &Intent,
    stop: watch::Sender<()>,
    s: &mut (impl AsyncRead + Unpin),
) -> Result<Option<Id>, Refusal> {
    let k = key(&hello.client_id);
    let mut waiting = Reservation(rt, None);
    loop {
        {
            let mut active = rt.active_session_client_id.lock().await;
            let mut state = rt.state.lock().await;
            if crate::session::paired(&mut state, hello).is_none() {
                return Err(Refusal::Denied);
            }
            let temporary = state
                .temporary
                .iter()
                .any(|c| c.client_id == hello.client_id);
            if rt.service_gate.as_ref().is_some_and(|gate| !*gate.borrow())
                || (!state.control_enabled && (rt.service_gate.is_some() || temporary))
            {
                return Err(Refusal::Paused);
            }
            let mut codes = rt.codes();
            if codes.checking.contains(&k) {
                return Err(Refusal::Denied);
            }
            let visitor = codes.guests.contains(&k);
            if temporary && !visitor {
                // Legacy session keys use their own reconnect policy.
                if active.is_some()
                    || codes.host.guest_open()
                    || codes.host.cleaning()
                    || codes.reservation.is_some()
                {
                    return Err(Refusal::Busy);
                }
                if codes.active.take().is_some() { codes.legacy_status = Some(crate::local::OfferStatus::GuestJoined); }
                if codes.long_term {
                    codes.host.replace_unused();
                }
                codes.legacy_guest = true;
                *active = Some(hello.client_id.clone());
                return Ok(None);
            }
            if active.is_some() && codes.live.is_none() {
                return Err(Refusal::Busy);
            }
            let action = if let Some(id) = waiting.1 {
                if codes.host.accepts_input(id) {
                    Some(Open::Live(id))
                } else if codes.host.reservation_live(now(), id) {
                    None
                } else {
                    return Err(Refusal::Busy);
                }
            } else if !state.control_enabled {
                Some(codes.host.open_viewer(k))
            } else if visitor {
                let token: Key = BASE64
                    .decode(&hello.auth_token)
                    .ok()
                    .and_then(|b| b.try_into().ok())
                    .ok_or(Refusal::Denied)?;
                Some(codes.host.open_guest(now(), k, &token, intent.automatic))
            } else {
                Some(codes.host.open_paired(
                    now(),
                    k,
                    intent.automatic,
                    intent.capabilities.guest_takeover && intent.take_over,
                ))
            };
            match action {
                Some(Open::Live(id)) => {
                    waiting.1 = None;
                    codes.reservation = None;
                    if visitor && codes.active.take().is_some() {
                        codes.legacy_status = Some(crate::local::OfferStatus::GuestJoined);
                    }
                    *active = Some(hello.client_id.clone());
                    codes.revoked_desktop = None;
                    codes.live = Some((id, stop, hello.client_id.clone()));
                    return Ok(Some(id));
                }
                Some(Open::StopGuest { old, reservation }) => {
                    waiting.1 = Some(reservation);
                    codes.reservation = Some(reservation);
                    codes.stop(Some(old));
                }
                Some(Open::GuestBusy) if intent.capabilities.guest_takeover => {
                    let who = codes
                        .live
                        .as_ref()
                        .and_then(|(_, _, client)| {
                            state.temporary.iter().find(|c| c.client_id == *client)
                        })
                        .map(|c| display_name(c, &state.temporary))
                        .unwrap_or_default();
                    return Err(Refusal::Guest(who));
                }
                Some(Open::TakenOver) => return Err(Refusal::Taken),
                Some(Open::Denied) => return Err(Refusal::Denied),
                Some(_) => return Err(Refusal::Busy),
                None => {}
            }
        }
        tokio::select! {
            _=s.read_u8()=>return Err(Refusal::Denied),
            _=tokio::time::sleep(Duration::from_millis(10))=>{}
        }
    }
}

impl HostRuntime {
    #[cfg(feature = "browser-tests")]
    pub fn browser_fixture(&self, number: deskpane_code::Number, drop: Option<&'static str>) -> Option<(u8, u8)> {
        assert!(deskpane_iroh::loopback_only());
        let mut codes = self.codes();
        codes.number = Some(number);
        if drop.is_some() {
            codes.drop_exchange = drop;
        }
        codes.host.attempts()
    }

    #[cfg(feature = "browser-tests")]
    pub(crate) fn drop_browser_frame(&self, frame: &str) -> bool {
        let mut codes = self.codes();
        if codes.drop_exchange == Some(frame) {
            codes.drop_exchange = if frame == "finish" { Some("result") } else { None };
            true
        } else {
            false
        }
    }

    pub async fn create_code(&self, purpose: Purpose, audio: bool) -> Option<Zeroizing<String>> {
        self.try_create_code(purpose, audio).await.ok()
    }
    pub(crate) async fn try_create_code(
        &self,
        purpose: Purpose,
        audio: bool,
    ) -> Result<Zeroizing<String>, &'static str> {
        self.create_offer(purpose, audio, None).await.map_err(deskpane_i18n::peer_message)
    }

    pub(crate) async fn create_offer(
        &self, purpose: Purpose, audio: bool, expected: Option<crate::local::OfferId>,
    ) -> Result<Zeroizing<String>, &'static str> {
        let state = self.state.lock().await;
        if !state.control_enabled || self.service_gate.as_ref().is_some_and(|g| !*g.borrow()) {
            return Err("Remote access is off.");
        }
        let mut codes = self.codes();
        codes.check_replacement(expected)?;
        if purpose == Purpose::Temporary {
            codes.endpoint.ok_or_else(deskpane_i18n::number_local)?;
        }
        if purpose == Purpose::LongTerm {
            if let Some(reason) = codes.pairing_blocker() {
                return Err(reason);
            }
        }
        let (id, code) = codes.host.create(now(), purpose, audio).map_err(|_| "Remote access is off.")?;
        let display = code.grouped();
        codes.active = None;
        codes.legacy_status = None;
        codes.current = Some(id);
        codes.offer_generation = rand::random();
        codes.offer_audio = audio;
        codes.long_term = purpose == Purpose::LongTerm;
        codes.created = codes.directory != crate::directory::DirectoryAccess::Off;
        Ok(display)
    }
    pub async fn revoke_code(&self) -> deskpane_host_core::Revocation {
        self.revoke_offer(None).await
    }

    pub(crate) async fn revoke_offer(&self, expected: Option<crate::local::OfferId>) -> deskpane_host_core::Revocation {
        use deskpane_host_core::Revocation;
        let retry = {
            let codes = self.codes();
            codes.current.filter(|id| codes.removal_failed == Some(*id))
                .filter(|_| expected.is_none_or(|g| g == codes.offer_id()))
                .and_then(|id| codes.removing.iter().find(|(code, _)| *code == id))
                .map(|(_, id)| id.clone())
        };
        if let Some(client) = retry {
            for withdrawal in self.unsaved_revocations(&client) {
                if self.persist(withdrawal).await.is_err() {
                    return Revocation::Pending;
                }
            }
            return Revocation::Done;
        }
        let mut state = self.state.lock().await;
        let mut next = state.clone();
        let result = {
            let mut codes = self.codes();
            // Compare and withdraw under one lock, including legacy windows.
            if expected.is_some_and(|g| g != codes.offer_id()) {
                return Revocation::Done;
            }
            if codes.active.take().is_some() { codes.legacy_status = Some(crate::local::OfferStatus::Withdrawn); }
            let Some(id) = codes.current else {
                return deskpane_host_core::Revocation::Done;
            };
            if codes.removing.iter().any(|(code, _)| *code == id) {
                return deskpane_host_core::Revocation::Pending;
            }
            let (status, stop) = codes.host.revoke(id);
            codes.stop(stop);
            next.temporary.retain(|c| {
                !codes.guests.contains(&key(&c.client_id))
                    || codes.host.guest(key(&c.client_id)).is_some()
            });
            status
        };
        self.adopt(&mut state, next);
        result
    }
}

/// What tests of the client have to see and to hold up in a real Host.
#[cfg(feature = "test-support")]
impl HostRuntime {
    pub fn code_attempts(&self) -> Option<(u8, u8)> {
        self.codes().host.attempts()
    }
    /// Nothing is saved until this is dropped.
    pub fn hold_disk(&self) -> std::sync::mpsc::Sender<()> {
        let (hold, held) = std::sync::mpsc::channel();
        let _ = self.saves.disk.submit(move || {
            let _ = held.recv();
        });
        hold
    }
}

#[cfg(target_os = "linux")]
fn sleep_ms() -> u64 {
    fn ms(clock: libc::clockid_t) -> u64 {
        let mut t = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // Both clocks are monotonic. Only BOOTTIME includes suspend.
        unsafe { libc::clock_gettime(clock, &mut t) };
        t.tv_sec as u64 * 1000 + t.tv_nsec as u64 / 1_000_000
    }
    ms(libc::CLOCK_BOOTTIME).saturating_sub(ms(libc::CLOCK_MONOTONIC))
}
#[cfg(windows)]
fn sleep_ms() -> u64 {
    #[link(name = "kernel32")]
    extern "system" {
        fn GetTickCount64() -> u64;
        fn QueryUnbiasedInterruptTime(time: *mut u64) -> i32;
    }
    let mut active = 0;
    unsafe {
        if QueryUnbiasedInterruptTime(&mut active) == 0 {
            return 0;
        }
        GetTickCount64().saturating_sub(active / 10000)
    }
}
#[cfg(target_os = "macos")]
fn sleep_ms() -> u64 {
    extern "C" {
        fn mach_continuous_time() -> u64;
        fn mach_absolute_time() -> u64;
        fn mach_timebase_info(info: *mut [u32; 2]) -> i32;
    }
    let mut info = [0, 1];
    unsafe {
        mach_timebase_info(&mut info);
        mach_continuous_time()
            .saturating_sub(mach_absolute_time())
            .saturating_mul(info[0] as u64)
            / info[1] as u64
            / 1_000_000
    }
}
#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
fn sleep_ms() -> u64 {
    0
}

// Discard a sample if preemption between the two clock reads could itself
// account for the apparent suspend. Retain the last reliable tick.
fn sleep_sample() -> Option<u64> {
    let start = std::time::Instant::now();
    let value = sleep_ms();
    (start.elapsed() < Duration::from_millis(50)).then_some(value)
}

pub async fn maintain(rt: Arc<HostRuntime>) {
    maintain_while(rt, |_| true).await
}

/// Codes also work while QUIC is off. The QUIC endpoint takes over when it
/// starts.
pub(crate) async fn maintain_without_quic(rt: Arc<HostRuntime>) {
    maintain_while(rt, |codes| codes.endpoint.is_none()).await
}

async fn maintain_while(rt: Arc<HostRuntime>, active: fn(&PairingCodes) -> bool) {
    let mut last = now();
    let mut slept = sleep_sample();
    let mut warned = false;
    loop {
        tokio::time::sleep(Duration::from_millis(500)).await;
        if !active(&rt.codes()) {
            last = now();
            slept = sleep_sample();
            continue;
        }
        let mut state = rt.state.lock().await;
        let mut next = state.clone();
        let mut checks = vec![];
        {
            let mut codes = rt.codes();
            let time = now();
            if let Some(current) = sleep_sample() {
                if slept.is_some_and(|previous| current.saturating_sub(previous) > 100) {
                    let stop = codes.host.resumed(last, time);
                    codes.stop(stop);
                }
                last = time;
                slept = Some(current);
            }
            codes.host.tick(time);
            checks.append(&mut codes.checks);
            next.temporary.retain(|c| {
                !codes.guests.contains(&key(&c.client_id))
                    || codes.host.guest(key(&c.client_id)).is_some()
            });
            if codes.live.as_ref().is_some_and(|(id, ..)| !codes.host.accepts_input(*id)) {
                codes.cleanup_started.get_or_insert_with(std::time::Instant::now);
            }
            let stalled = codes.restart_required();
            if stalled && !warned {
                tracing::warn!("Desktop cleanup is stalled. Restart the host.");
            }
            warned = stalled;
        }
        if !checks.is_empty() || state.temporary.len() != next.temporary.len() {
            rt.adopt(&mut state, next)
        }
        drop(state);
        for check in checks {
            let runtime = rt.clone();
            tokio::spawn(async move {
                let tls = runtime.codes().tls_ids.get(&check.key).cloned();
                let quic = || Some(deskpane_iroh::device_id(EndpointId::from_bytes(&check.key).ok()?));
                let Some(id) = tls.or_else(quic) else {
                    return;
                };
                while runtime.reconcile(&check, &id).await.is_err() {
                    tokio::time::sleep(Duration::from_secs(2)).await;
                }
            });
        }
    }
}

#[cfg(test)]
mod tests;
