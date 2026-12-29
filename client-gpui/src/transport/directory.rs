//! Lookups in the directory of short numbers, see `protocol/directory.md`.
//! It only yields a route. The code exchange, or the saved key of a paired
//! Host, decides who answers there.
use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, Instant},
};

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use deskpane_code::Number;
use deskpane_iroh::{EndpointAddr, EndpointId, RelayUrl, iroh::Signature};
use parking_lot::Mutex;
use tokio::sync::watch;

const PUBLIC: &str = "https://id.deskpane.app";
/// Another address for a test or a private directory, or `off`.
#[cfg(not(test))]
const DIRECTORY_VAR: &str = "DESKPANE_DIRECTORY_URL";
const PREFIX: &[u8] = b"deskpane-directory-v1\0";
const HEAD: usize = PREFIX.len() + 1 + 32 + 8 + 2;
const SIGNATURE: usize = 64;
const MAX_RECORD: usize = HEAD + 255 + SIGNATURE;
const MAX_ANSWER: usize = 4096;
const TIMEOUT: Duration = Duration::from_secs(if cfg!(test) { 3 } else { 8 });
/// Shorter, so that a lost network is told apart from a lost answer.
const CONNECT: Duration = Duration::from_secs(if cfg!(test) { 2 } else { 6 });
/// A paired Host that does not answer is looked up at most this often.
const PER_HOST: Duration = Duration::from_secs(5 * 60);
/// A number can move to another Host, so its route is not kept for longer.
const KEEP: Duration = Duration::from_secs(5 * 60);
const FIRST_WAIT: Duration = Duration::from_secs(15);
const LONGEST_WAIT: Duration = Duration::from_secs(60 * 60);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Lookup {
    Found(EndpointAddr),
    NotFound,
    /// The directory limits this address. Try again after the wait.
    Limited(Duration),
    Unavailable,
}

/// A relay from the directory, and when the answer was complete.
pub(super) type Named = (RelayUrl, tokio::time::Instant);

#[derive(Default)]
struct State {
    /// Nothing is asked before this moment.
    wait: Option<Instant>,
    /// The directory itself named that moment, so it can be shown.
    limited: bool,
    failures: u32,
    /// What the directory said about a paired Host, and when it was asked.
    asked: HashMap<EndpointId, (Option<Named>, Instant)>,
    /// Questions on their way. Every connection to the Host gets the answer.
    asking: HashMap<EndpointId, watch::Receiver<Option<Option<Named>>>>,
    /// Relays over which a paired Host itself has answered since the start, and
    /// whether it has also accepted a session there.
    routes: HashMap<EndpointId, (RelayUrl, bool)>,
    learned: Option<async_channel::Sender<(EndpointId, RelayUrl)>>,
    /// The last number that was found. A wrong code does not ask again.
    found: Option<(String, EndpointAddr, Instant)>,
}

pub struct Directory {
    base: Option<String>,
    state: Mutex<State>,
}

#[cfg(test)]
thread_local! {
    /// Used by a controller that a test starts on this thread.
    pub(crate) static TEST_DIRECTORY: std::cell::RefCell<Option<String>> =
        const { std::cell::RefCell::new(None) };
}

impl Directory {
    pub fn open_default() -> Self {
        #[cfg(not(test))]
        let base = std::env::var(DIRECTORY_VAR).ok();
        // Tests of this crate never reach the public directory by accident, nor
        // one that is set where they run.
        #[cfg(test)]
        let base = TEST_DIRECTORY.with_borrow(Clone::clone).or(Some("off".into()));
        Self::new(base.as_deref().unwrap_or(PUBLIC))
    }

    pub fn new(base: &str) -> Self {
        let local = |url: &reqwest::Url| matches!(url.host_str(), Some("127.0.0.1" | "[::1]"));
        let base = reqwest::Url::parse(base).ok().filter(|url| {
            (url.scheme() == "https" && !deskpane_iroh::loopback_only())
                || (url.scheme() == "http" && local(url))
        });
        Self {
            base: base.map(|url| url.as_str().trim_end_matches('/').to_owned()),
            state: Mutex::default(),
        }
    }

    pub async fn number(&self, number: &Number) -> Lookup {
        let digits = number.digits();
        if let Some((known, addr, at)) = &self.state.lock().found
            && known == digits
            && at.elapsed() < KEEP
        {
            return Lookup::Found(addr.clone());
        }
        let (result, _) = self.ask(&format!("numbers/{digits}"), None).await;
        if let Lookup::Found(addr) = &result {
            self.state.lock().found = Some((digits.to_owned(), addr.clone(), Instant::now()));
        }
        result
    }

    /// The Host behind the last number did not answer.
    pub fn forget_number(&self) {
        self.state.lock().found = None;
    }

    /// The relay that the directory names for a paired Host, for a connection
    /// that the user wants and that failed. Never call it to check who is
    /// reachable. All connections to one Host share the question and its answer.
    pub(super) async fn paired(self: &Arc<Self>, id: EndpointId) -> Option<Named> {
        let mut answer = {
            let mut state = self.state.lock();
            let now = Instant::now();
            state.asked.retain(|_, (_, at)| now.duration_since(*at) < PER_HOST);
            if let Some((relay, _)) = state.asked.get(&id) {
                return relay.clone();
            }
            if let Some(answer) = state.asking.get(&id) {
                answer.clone()
            } else if self.base.is_none() || waiting(&state, now) {
                return None;
            } else {
                let (tx, rx) = watch::channel(None);
                state.asking.insert(id, rx.clone());
                let this = self.clone();
                // Whoever asked first may give up before the answer arrives.
                tokio::spawn(async move {
                    let (result, sent) = this.ask(&format!("keys/{id}"), Some(id)).await;
                    let relay = match &result {
                        Lookup::Found(addr) => addr.relay_urls().next().cloned(),
                        _ => None,
                    };
                    let relay = relay.map(|relay| (relay, tokio::time::Instant::now()));
                    let mut state = this.state.lock();
                    state.asking.remove(&id);
                    // A lost or foreign answer is no reason to ask again soon.
                    if sent {
                        state.asked.insert(id, (relay.clone(), now));
                    }
                    drop(state);
                    tx.send_replace(Some(relay));
                });
                rx
            }
        };
        answer.wait_for(Option::is_some).await.ok()?.clone().flatten()
    }

    /// What the last question about this Host has brought, without asking. The
    /// Host has signed it, but has not answered over that relay.
    pub(super) fn named(&self, id: EndpointId) -> Option<RelayUrl> {
        let state = self.state.lock();
        let (named, at) = state.asked.get(&id)?;
        named.as_ref().filter(|_| at.elapsed() < PER_HOST).map(|(relay, _)| relay.clone())
    }

    /// A question on its way, which the test answers.
    #[cfg(test)]
    pub(super) fn ask_the_test(self: &Arc<Self>, id: EndpointId) -> impl FnOnce(Option<RelayUrl>) + Send + use<> {
        let (tx, rx) = watch::channel(None);
        let this = self.clone();
        let mut state = self.state.lock();
        state.asked.remove(&id);
        state.asking.insert(id, rx);
        move |relay| {
            let relay = relay.map(|relay| (relay, tokio::time::Instant::now()));
            let mut state = this.state.lock();
            state.asking.remove(&id);
            state.asked.insert(id, (relay.clone(), Instant::now()));
            drop(state);
            tx.send_replace(Some(relay));
        }
    }

    #[cfg(test)]
    pub(super) fn is_asking(&self, id: EndpointId) -> bool {
        self.state.lock().asking.contains_key(&id)
    }

    #[cfg(test)]
    pub(super) fn pause_left(&self) -> Duration {
        let until = self.state.lock().wait;
        until.map_or(Duration::ZERO, |until| until.saturating_duration_since(Instant::now()))
    }

    /// The whole answer about this key, always asked anew.
    #[cfg(test)]
    pub(super) async fn key(&self, id: EndpointId) -> Lookup {
        self.ask(&format!("keys/{id}"), Some(id)).await.0
    }

    /// The relay over which this paired Host has answered.
    pub fn route(&self, id: EndpointId) -> Option<RelayUrl> {
        self.state.lock().routes.get(&id).map(|(relay, _)| relay.clone())
    }

    /// Only the Host itself can confirm a route, by answering with its key.
    /// Later dials try it, also if the Host refused this session.
    pub(crate) fn answered(&self, id: EndpointId, relay: RelayUrl) {
        let mut state = self.state.lock();
        if state.routes.get(&id).is_none_or(|(known, _)| *known != relay) {
            state.routes.insert(id, (relay, false));
        }
    }

    /// The Host has also accepted a session on a connection over this relay.
    pub(crate) fn accepted(&self, id: EndpointId, relay: RelayUrl) {
        let mut state = self.state.lock();
        let route = (relay.clone(), true);
        if state.routes.insert(id, route.clone()).as_ref() != Some(&route)
            && let Some(learned) = &state.learned
        {
            let _ = learned.try_send((id, relay));
        }
    }

    pub(super) fn is_accepted(&self, id: EndpointId, relay: &RelayUrl) -> bool {
        self.state.lock().routes.get(&id).is_some_and(|(known, accepted)| *accepted && known == relay)
    }

    /// Every new route of an accepted session, of any kind, to be saved.
    pub fn learned(&self) -> async_channel::Receiver<(EndpointId, RelayUrl)> {
        let (tx, rx) = async_channel::unbounded();
        self.state.lock().learned = Some(tx);
        rx
    }

    /// Also tells whether the directory can have received the question.
    async fn ask(&self, path: &str, expected: Option<EndpointId>) -> (Lookup, bool) {
        let Some(base) = &self.base else {
            return (Lookup::Unavailable, false);
        };
        {
            let state = self.state.lock();
            let now = Instant::now();
            if waiting(&state, now) {
                // Only a limit of the directory itself has a time to name.
                let result = match state.limited {
                    true => Lookup::Limited(state.wait.unwrap() - now),
                    false => Lookup::Unavailable,
                };
                return (result, false);
            }
        }
        // The pause that the head of this answer has asked for.
        let mut named = None;
        let head = |retry| named = Some(self.pause(retry));
        let answer = fetch(&format!("{base}/v1/{path}"), head).await;
        let result = match &answer {
            Ok((status, retry, body)) => parse(*status, *retry, body, expected),
            Err(_) => Lookup::Unavailable,
        };
        let mut state = self.state.lock();
        let now = Instant::now();
        match &result {
            Lookup::Limited(wait) => {
                state.failures = 0;
                state.pause(named.unwrap_or(now + *wait), true);
            }
            _ if answer.is_err() || !matches!(result, Lookup::Unavailable) => {
                // A user can press the button again at once after a lost
                // network. Only an answer that was not ours asks for a pause.
                if !waiting(&state, now) {
                    state.failures = 0;
                    state.wait = None;
                }
            }
            _ => {
                let wait = FIRST_WAIT.saturating_mul(1 << state.failures.min(8)).min(LONGEST_WAIT);
                state.pause((now + wait).max(named.unwrap_or(now)), false);
                state.failures = state.failures.saturating_add(1);
            }
        }
        (result, !matches!(answer, Err(NoAnswer { sent: false })))
    }

    /// The head of an answer asks for a pause. It counts at once, because the
    /// body can take long or the lookup can be given up before it arrives.
    fn pause(&self, seconds: u64) -> Instant {
        // Whoever sent it must not stop all other lookups for longer.
        let until = Instant::now() + Duration::from_secs(seconds).min(LONGEST_WAIT);
        self.state.lock().pause(until, false);
        until
    }
}

impl State {
    /// Of several requests the longest pause counts, with its own reason. The
    /// same moment comes back when the body has told whose pause it is.
    fn pause(&mut self, until: Instant, limited: bool) {
        if self.wait.is_none_or(|wait| wait <= until) {
            self.wait = Some(until);
            self.limited = limited;
        }
    }
}

fn waiting(state: &State, now: Instant) -> bool {
    state.wait.is_some_and(|until| now < until)
}

struct NoAnswer {
    /// False only if no connection was made.
    sent: bool,
}

async fn fetch(url: &str, pause: impl FnOnce(u64)) -> Result<(u16, Option<u64>, Vec<u8>), NoAnswer> {
    let end = tokio::time::Instant::now() + TIMEOUT;
    let client = || {
        // As in the updater: ring, without changing the process default.
        #[allow(deprecated)]
        let provider = rustls::crypto::ring::default_provider();
        let roots =
            rustls::RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        let tls = rustls::ClientConfig::builder_with_provider(provider.into())
            .with_safe_default_protocol_versions()
            .ok()?
            .with_root_certificates(roots)
            .with_no_client_auth();
        reqwest::Client::builder()
            .tls_backend_preconfigured(tls)
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .connect_timeout(CONNECT)
            .build()
            .ok()
    };
    let request = client().ok_or(NoAnswer { sent: false })?.get(url);
    let request = request.header("accept", "application/json").send();
    let mut response = match tokio::time::timeout_at(end, request).await {
        Ok(Ok(response)) => response,
        Ok(Err(err)) => return Err(NoAnswer { sent: !err.is_connect() }),
        Err(_) => return Err(NoAnswer { sent: true }),
    };
    let status = response.status().as_u16();
    let retry = response
        .headers()
        .get("retry-after")
        .and_then(|value| value.to_str().ok()?.parse().ok());
    if let Some(seconds) = retry {
        pause(seconds);
    }
    let mut body = Vec::new();
    loop {
        match tokio::time::timeout_at(end, response.chunk()).await {
            Ok(Ok(Some(chunk))) if body.len() + chunk.len() <= MAX_ANSWER => {
                body.extend_from_slice(&chunk);
            }
            Ok(Ok(None)) => return Ok((status, retry, body)),
            // Not an answer of the directory.
            _ => return Ok((status, retry, Vec::new())),
        }
    }
}

/// Others can answer in place of the directory, also with JSON. Only its own
/// format counts, together with the status that belongs to it.
fn parse(status: u16, retry: Option<u64>, body: &[u8], expected: Option<EndpointId>) -> Lookup {
    let json: serde_json::Value = serde_json::from_slice(body).unwrap_or_default();
    match (status, json["error"].as_str(), json["record"].as_str()) {
        (200, None, Some(record)) => match verify(record) {
            Some(addr) if expected.is_none_or(|id| id == addr.id) => Lookup::Found(addr),
            _ => Lookup::Unavailable,
        },
        (404, Some("not_found"), _) => Lookup::NotFound,
        (429, Some("limited"), _) => {
            Lookup::Limited(Duration::from_secs(retry.unwrap_or(60)).min(LONGEST_WAIT))
        }
        _ => Lookup::Unavailable,
    }
}

fn verify(record: &str) -> Option<EndpointAddr> {
    let bytes = URL_SAFE_NO_PAD.decode(record).ok()?;
    if !(HEAD + SIGNATURE..=MAX_RECORD).contains(&bytes.len()) || !bytes.starts_with(PREFIX) {
        return None;
    }
    let (message, signature) = bytes.split_at(bytes.len() - SIGNATURE);
    let field = &message[PREFIX.len()..];
    // Put and change. A removed Host has no route.
    if !matches!(field[0], 1 | 2) {
        return None;
    }
    let id = EndpointId::from_bytes(field[1..33].try_into().ok()?).ok()?;
    let (length, relay) = message[HEAD - 2..].split_at(2);
    if relay.len() != u16::from_be_bytes(length.try_into().ok()?) as usize {
        return None;
    }
    id.verify(message, &Signature::from_bytes(signature.try_into().ok()?)).ok()?;
    let relay = std::str::from_utf8(relay).ok()?;
    let url = reqwest::Url::parse(relay).ok()?;
    if url.scheme() != "https"
        || url.as_str() != relay
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return None;
    }
    // The relay of an isolated test speaks HTTP, but a record needs HTTPS.
    #[cfg(test)]
    let relay = &relay.replacen("https://127.0.0.1:", "http://127.0.0.1:", 1);
    Some(EndpointAddr::new(id).with_relay_url(relay.parse().ok()?))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use deskpane_iroh::SecretKey;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    pub(crate) fn record(key: &SecretKey, operation: u8, relay: &str) -> String {
        let mut bytes = PREFIX.to_vec();
        bytes.push(operation);
        bytes.extend(key.public().as_bytes());
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap();
        bytes.extend((now.as_millis() as u64).to_be_bytes());
        bytes.extend((relay.len() as u16).to_be_bytes());
        bytes.extend(relay.as_bytes());
        bytes.extend(key.sign(&bytes).to_bytes());
        URL_SAFE_NO_PAD.encode(bytes)
    }

    /// Answers every request with the same response and counts them.
    pub(crate) async fn serve(response: String) -> (String, Arc<AtomicUsize>) {
        let socket = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let url = format!("http://{}", socket.local_addr().unwrap());
        let count = Arc::new(AtomicUsize::new(0));
        let seen = count.clone();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = socket.accept().await {
                let mut request = [0; 2048];
                let _ = stream.read(&mut request).await;
                seen.fetch_add(1, Ordering::SeqCst);
                let _ = stream.write_all(response.as_bytes()).await;
            }
        });
        (url, count)
    }

    pub(crate) fn http(status: u16, headers: &str, body: &str) -> String {
        format!("HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n{headers}\r\n{body}", body.len())
    }

    #[test]
    fn published_vectors_and_forged_records() {
        let vectors: serde_json::Value = serde_json::from_str(include_str!(
            "../../../protocol/test-vectors/directory-v1.json"
        ))
        .unwrap();
        for vector in vectors["records"].as_array().unwrap() {
            let addr = verify(vector["record"].as_str().unwrap());
            if vector["operation"] == 3 {
                assert!(addr.is_none());
                continue;
            }
            let addr = addr.unwrap();
            let relay: RelayUrl = vector["relay"].as_str().unwrap().parse().unwrap();
            assert_eq!(addr.relay_urls().collect::<Vec<_>>(), [&relay]);
        }
        let key = SecretKey::generate();
        let good = record(&key, 1, "https://relay.example.org/");
        assert_eq!(verify(&good).unwrap().id, key.public());
        let mut bytes = URL_SAFE_NO_PAD.decode(&good).unwrap();
        bytes[PREFIX.len()] = 2;
        assert!(verify(&URL_SAFE_NO_PAD.encode(&bytes)).is_none());
        for (operation, relay) in [
            (3, "https://relay.example.org/"),
            (1, "http://relay.example.org/"),
            (1, "https://relay.example.org"),
            (1, "https://user@relay.example.org/"),
            (1, "https://relay.example.org/?q"),
            (1, ""),
        ] {
            assert!(verify(&record(&key, operation, relay)).is_none(), "{relay}");
        }
    }

    #[test]
    fn only_the_format_of_the_directory_counts() {
        let key = SecretKey::generate();
        let body = format!(r#"{{"record":"{}"}}"#, record(&key, 1, "https://relay.example.org/"));
        assert!(matches!(parse(200, None, body.as_bytes(), Some(key.public())), Lookup::Found(_)));
        // Another key than the one that was asked for.
        let other = SecretKey::generate().public();
        assert_eq!(parse(200, None, body.as_bytes(), Some(other)), Lookup::Unavailable);
        assert_eq!(parse(404, None, br#"{"error":"not_found"}"#, None), Lookup::NotFound);
        assert_eq!(
            parse(429, Some(7), br#"{"error":"limited"}"#, None),
            Lookup::Limited(Duration::from_secs(7))
        );
        for (status, body) in [
            (429, "error code: 1015"),
            (429, r#"{"error_code":1015,"status":429}"#),
            (503, r#"{"error":"limited"}"#),
            (404, "<html>"),
            (200, r#"{"error":"not_found"}"#),
            (404, r#"{"error_code":1000,"status":404}"#),
            (503, r#"{"error":"unavailable"}"#),
        ] {
            assert_eq!(parse(status, Some(7), body.as_bytes(), None), Lookup::Unavailable, "{body}");
        }
    }

    #[tokio::test]
    async fn waits_after_a_limit_and_doubles_after_foreign_answers() {
        let number = Number::parse("482 913 053").unwrap();
        let (url, count) = serve(http(429, "Retry-After: 40\r\n", r#"{"error":"limited"}"#)).await;
        let directory = Directory::new(&url);
        assert_eq!(directory.number(&number).await, Lookup::Limited(Duration::from_secs(40)));
        assert!(matches!(directory.number(&number).await,
            Lookup::Limited(wait) if wait > Duration::from_secs(30)));
        assert_eq!(count.load(Ordering::SeqCst), 1);

        // 1015 of the edge in front of the directory, without and with a pause.
        for (header, first) in [("", 15), ("Retry-After: 7\r\n", 15), ("Retry-After: 90\r\n", 90)] {
            let (url, count) = serve(http(429, header, "error code: 1015")).await;
            let directory = Directory::new(&url);
            let left = || {
                let wait = directory.state.lock().wait.unwrap();
                wait.saturating_duration_since(Instant::now()).as_secs_f32().round() as u64
            };
            assert_eq!(directory.number(&number).await, Lookup::Unavailable);
            assert_eq!(left(), first);
            assert_eq!(directory.number(&number).await, Lookup::Unavailable);
            assert_eq!(count.load(Ordering::SeqCst), 1);
            directory.state.lock().wait = None;
            assert_eq!(directory.number(&number).await, Lookup::Unavailable);
            assert_eq!(left(), first.max(30));
        }
    }

    #[tokio::test]
    async fn no_answer_pauses_lookups_for_more_than_an_hour() {
        let number = Number::parse("482913053").unwrap();
        // The last one does not fit into 64 bits, so it counts as no pause.
        for (seconds, known) in [
            ("3600", true),
            ("3601", true),
            ("18446744073709551615", true),
            ("99999999999999999999", false),
        ] {
            for (status, body) in [(429, r#"{"error":"limited"}"#), (429, "error code: 1015"), (503, "")] {
                let header = format!("Retry-After: {seconds}\r\n");
                let (url, _) = serve(http(status, &header, body)).await;
                let directory = Directory::new(&url);
                directory.number(&number).await;
                let left = directory.state.lock().wait.unwrap() - Instant::now();
                let most = if known { LONGEST_WAIT } else { Duration::from_secs(60) };
                assert!(left <= most, "{seconds} {body} {left:?}");
                assert!(!known || left > LONGEST_WAIT - Duration::from_secs(20), "{left:?}");
            }
        }
    }

    #[tokio::test]
    async fn a_pause_counts_even_if_the_body_never_arrives() {
        let head = "HTTP/1.1 429 X\r\nRetry-After: 90\r\nContent-Length: 20\r\n\r\n";
        let socket = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let directory = Directory::new(&format!("http://{}", socket.local_addr().unwrap()));
        let number = Number::parse("482913053").unwrap();
        let count = Arc::new(AtomicUsize::new(0));
        let accepted = count.clone();
        tokio::spawn(async move {
            let mut open = Vec::new();
            while let Ok((mut stream, _)) = socket.accept().await {
                accepted.fetch_add(1, Ordering::SeqCst);
                let _ = stream.read(&mut [0; 2048]).await;
                let _ = stream.write_all(head.as_bytes()).await;
                open.push(stream);
            }
        });
        let left = || {
            let until = directory.state.lock().wait.expect("a pause");
            until.saturating_duration_since(Instant::now())
        };
        for (asked, give_up) in [(1, true), (2, false)] {
            let mut lookup = Box::pin(directory.number(&number));
            tokio::select! {
                result = &mut lookup => panic!("{result:?} without a body"),
                () = async {
                    while directory.state.lock().wait.is_none_or(|until| until <= Instant::now()) {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                } => {}
            }
            // The head has arrived and the body has not.
            assert!(left() > Duration::from_secs(80));
            assert_eq!(directory.number(&number).await, Lookup::Unavailable);
            if give_up {
                drop(lookup);
            } else {
                assert_eq!(lookup.await, Lookup::Unavailable);
            }
            assert!(left() > Duration::from_secs(80));
            assert_eq!(directory.number(&number).await, Lookup::Unavailable);
            assert_eq!(count.load(Ordering::SeqCst), asked);
            // The pause is over, so the next lookup is sent.
            directory.state.lock().wait = Some(Instant::now());
        }
    }

    #[tokio::test]
    async fn a_late_answer_does_not_end_the_pause_of_another_request() {
        let limited = http(429, "Retry-After: 40\r\n", r#"{"error":"limited"}"#);
        let short = http(429, "Retry-After: 5\r\n", r#"{"error":"limited"}"#);
        let cut = "HTTP/1.1 429 X\r\nRetry-After: 5\r\nContent-Length: 20\r\n\r\n".to_owned();
        let missing = http(404, "", r#"{"error":"not_found"}"#);
        let foreign = http(429, "", "error code: 1015");
        for late in [missing, short, cut, foreign, String::new()] {
            let socket = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
            let directory = Directory::new(&format!("http://{}", socket.local_addr().unwrap()));
            let number = Number::parse("482913053").unwrap();
            let answers = async {
                let (mut first, _) = socket.accept().await.unwrap();
                let (mut second, _) = socket.accept().await.unwrap();
                let mut request = [0; 2048];
                first.read(&mut request).await.unwrap();
                second.read(&mut request).await.unwrap();
                second.write_all(limited.as_bytes()).await.unwrap();
                while directory.state.lock().wait.is_none() {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                first.write_all(late.as_bytes()).await.unwrap();
            };
            let all = async {
                tokio::join!(directory.number(&number), directory.number(&number), answers)
            };
            tokio::time::timeout(Duration::from_secs(20), all).await.expect("both lookups and a pause");
            let until = directory.state.lock().wait.unwrap();
            assert!(until - Instant::now() > Duration::from_secs(35), "{late}");
            // The third question is not sent before that.
            let third = tokio::time::timeout(Duration::from_secs(1), directory.number(&number));
            assert!(!matches!(third.await.unwrap(), Lookup::Found(_) | Lookup::NotFound));
            let accepted = tokio::time::timeout(Duration::from_millis(100), socket.accept()).await;
            assert!(accepted.is_err());
        }
    }

    #[tokio::test]
    async fn the_longest_pause_keeps_its_own_reason() {
        let limited = |wait| http(429, &format!("Retry-After: {wait}\r\n"), r#"{"error":"limited"}"#);
        let foreign = |wait| http(429, &format!("Retry-After: {wait}\r\n"), "error code: 1015");
        let unnamed = http(429, "", "error code: 1015");
        for (long, short, ours) in [
            (limited(90), foreign(40), true),
            (limited(90), unnamed, true),
            (foreign(90), limited(40), false),
            // Without a time it is a minute.
            (foreign(90), http(429, "", r#"{"error":"limited"}"#), false),
        ] {
            for long_first in [true, false] {
                let socket = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
                let directory = Directory::new(&format!("http://{}", socket.local_addr().unwrap()));
                let number = Number::parse("482913053").unwrap();
                let (mut one, mut two) =
                    (Box::pin(directory.number(&number)), Box::pin(directory.number(&number)));
                let asked = async {
                    let mut streams = Vec::new();
                    for _ in 0..2 {
                        let (mut stream, _) = socket.accept().await.unwrap();
                        stream.read(&mut [0; 2048]).await.unwrap();
                        streams.push(stream);
                    }
                    streams
                };
                let mut streams = tokio::select! {
                    streams = asked => streams,
                    result = &mut one => panic!("{result:?}"),
                    result = &mut two => panic!("{result:?}"),
                };
                let answers = if long_first { [&long, &short] } else { [&short, &long] };
                streams.remove(0).write_all(answers[0].as_bytes()).await.unwrap();
                // The first answer has done all it can before the second comes.
                let last = tokio::select! {
                    _ = &mut one => two,
                    _ = &mut two => one,
                };
                streams.remove(0).write_all(answers[1].as_bytes()).await.unwrap();
                last.await;
                let left = match directory.number(&number).await {
                    Lookup::Limited(left) if ours => left,
                    Lookup::Unavailable if !ours => {
                        directory.state.lock().wait.unwrap() - Instant::now()
                    }
                    other => panic!("{other:?} after {answers:?}"),
                };
                assert!(left > Duration::from_secs(80) && left <= Duration::from_secs(90), "{left:?}");
            }
        }
    }

    #[tokio::test]
    async fn asks_once_per_number_and_paired_host() {
        let key = SecretKey::generate();
        let body = format!(r#"{{"record":"{}"}}"#, record(&key, 1, "https://relay.example.org/"));
        let (url, count) = serve(http(200, "", &body)).await;
        let directory = Arc::new(Directory::new(&url));
        let number = Number::parse("482913053").unwrap();
        for _ in 0..3 {
            assert!(matches!(directory.number(&number).await, Lookup::Found(_)));
        }
        assert_eq!(count.load(Ordering::SeqCst), 1);
        directory.forget_number();
        directory.number(&number).await;
        assert_eq!(count.load(Ordering::SeqCst), 2);
        // The number may belong to another Host by now.
        if let Some((_, _, at)) = &mut directory.state.lock().found {
            *at = at.checked_sub(KEEP).unwrap();
        }
        directory.number(&number).await;
        assert_eq!(count.load(Ordering::SeqCst), 3);

        // Everyone who asks within five minutes gets the same answer.
        let relay: RelayUrl = "https://relay.example.org/".parse().unwrap();
        let (one, two) = tokio::join!(directory.paired(key.public()), directory.paired(key.public()));
        let one = one.unwrap();
        assert_eq!(one.0, relay);
        // It is one answer, also in when it arrived.
        assert_eq!([two, directory.paired(key.public()).await], [Some(one.clone()), Some(one)]);
        assert_eq!(count.load(Ordering::SeqCst), 4);
        // The answer alone is not a route of the Host.
        assert!(directory.route(key.public()).is_none());
        // Another Host has its own five minutes, but this answer is not its.
        assert!(directory.paired(SecretKey::generate().public()).await.is_none());
        assert_eq!(count.load(Ordering::SeqCst), 5);
    }

    #[tokio::test]
    async fn a_paired_host_is_asked_for_once_in_five_minutes_whatever_the_answer() {
        let (id, other) = (SecretKey::generate().public(), SecretKey::generate().public());
        // Nobody listens there, so the directory was not asked. The socket keeps
        // the port, or a server of another test could get it.
        let silent = tokio::net::TcpSocket::new_v4().unwrap();
        silent.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let port = silent.local_addr().unwrap().port();
        let nowhere = Arc::new(Directory::new(&format!("http://127.0.0.1:{port}")));
        assert!(nowhere.paired(id).await.is_none());
        assert!(nowhere.state.lock().asked.is_empty());
        drop(silent);

        let back = |directory: &Directory, id, time| {
            let mut state = directory.state.lock();
            let (_, at) = state.asked.get_mut(&id).unwrap();
            *at = at.checked_sub(time).unwrap();
            // Only the time of this Host is tested here.
            state.wait = None;
        };
        // It reads the question and says nothing, or something foreign.
        for answer in [String::new(), http(503, "", "")] {
            let (url, count) = serve(answer).await;
            let directory = Arc::new(Directory::new(&url));
            let asked = || count.load(Ordering::SeqCst);
            assert!(directory.paired(id).await.is_none());
            back(&directory, id, PER_HOST - Duration::from_secs(60));
            assert!(directory.paired(id).await.is_none());
            assert_eq!(asked(), 1);
            assert!(directory.paired(other).await.is_none());
            assert_eq!(asked(), 2);
            back(&directory, id, Duration::from_secs(60));
            assert!(directory.paired(id).await.is_none());
            assert_eq!(asked(), 3);
        }
    }

    #[tokio::test]
    async fn a_question_for_a_paired_host_outlives_who_asked() {
        let key = SecretKey::generate();
        let id = key.public();
        let body = format!(r#"{{"record":"{}"}}"#, record(&key, 1, "https://relay.example.org/"));
        let socket = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let directory = Arc::new(Directory::new(&format!("http://{}", socket.local_addr().unwrap())));
        let ask = |directory: &Arc<Directory>| {
            let directory = directory.clone();
            tokio::spawn(async move { directory.paired(id).await })
        };
        let first = ask(&directory);
        let shared = async {
            let (mut stream, _) = socket.accept().await.unwrap();
            first.abort();
            let _ = first.await;
            let second = ask(&directory);
            let _ = stream.read(&mut [0; 2048]).await;
            stream.write_all(http(200, "", &body).as_bytes()).await.unwrap();
            second.await.unwrap().unwrap()
        };
        let (relay, _) = tokio::time::timeout(Duration::from_secs(20), shared).await.expect("one question");
        assert_eq!(relay.as_str(), "https://relay.example.org/");
        assert!(tokio::time::timeout(Duration::from_millis(100), socket.accept()).await.is_err());

        let learned = directory.learned();
        for relay in ["https://one.example.org", "https://one.example.org", "https://two.example.org"] {
            directory.answered(id, relay.parse().unwrap());
            assert_eq!(directory.route(id), Some(relay.parse().unwrap()));
        }
        assert!(learned.try_recv().is_err());
        for relay in ["https://one.example.org", "https://one.example.org", "https://two.example.org"] {
            directory.accepted(id, relay.parse().unwrap());
            directory.answered(id, relay.parse().unwrap());
        }
        let urls: Vec<RelayUrl> = std::iter::from_fn(|| learned.try_recv().ok()).map(|(_, url)| url).collect();
        assert_eq!(urls, ["https://one.example.org", "https://two.example.org"].map(|u| u.parse().unwrap()));
        assert_eq!(directory.route(id), urls.last().cloned());
    }

    #[tokio::test]
    async fn an_isolated_run_never_reaches_a_public_directory() {
        assert!(Directory::open_default().base.is_none());
        assert!(Directory::new("off").base.is_none());
        assert!(Directory::new("http://id.deskpane.app").base.is_none());
        if deskpane_iroh::loopback_only() {
            assert!(Directory::new(PUBLIC).base.is_none());
        }
    }
}
