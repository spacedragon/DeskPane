use crate::session::HostRuntime;
use deskpane_host_core::{
    directory::{Reply, Report, Reporter, Update},
    Time,
};
use deskpane_iroh::{Endpoint, SecretKey};
use std::{
    path::Path,
    sync::{Arc, OnceLock},
    time::{Duration, Instant, SystemTime},
};
use tokio::sync::oneshot;

pub(crate) fn now() -> Time {
    static START: OnceLock<Instant> = OnceLock::new();
    Time {
        mono_ms: START.get_or_init(Instant::now).elapsed().as_millis() as u64,
        unix_ms: SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64,
    }
}

pub(crate) fn client() -> Result<reqwest::Client, reqwest::Error> {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(20))
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .build()
}

pub(crate) async fn put(
    client: &reqwest::Client,
    url: &str,
    body: Vec<u8>,
) -> Result<Reply, reqwest::Error> {
    let mut response = client
        .put(url)
        .header("content-type", "application/json")
        .body(body)
        .send()
        .await?;
    let retry = response
        .headers()
        .get("retry-after")
        .and_then(|h| h.to_str().ok())
        .and_then(|s| s.parse::<u64>().ok());
    let status = response.status().as_u16();
    let mut data = Vec::new();
    loop {
        match response.chunk().await {
            Ok(Some(chunk)) if chunk.len() <= 4096 - data.len() => data.extend_from_slice(&chunk),
            Ok(None) => return Ok(Reply::parse(status, &data, retry)),
            // An incomplete body cannot confirm a directory operation. Keep
            // the status and Retry-After for the edge backoff policy.
            _ => return Ok(Reply::parse(status, &[], retry)),
        }
    }
}

pub(crate) async fn save(path: &Path, reporter: &Reporter) -> bool {
    save_bytes(path, reporter.snapshot()).await
}

async fn save_bytes(path: &Path, data: Vec<u8>) -> bool {
    let path = path.to_owned();
    tokio::task::spawn_blocking(move || -> std::io::Result<()> {
        use std::io::Write;
        let mut file = tempfile::NamedTempFile::new_in(path.parent().unwrap())?;
        file.write_all(&data)?;
        file.as_file().sync_all()?;
        file.persist(path)?;
        Ok(())
    })
    .await
    .is_ok_and(|r| r.is_ok())
}

pub(crate) fn snapshot_name(endpoint: deskpane_iroh::EndpointId, url: &reqwest::Url) -> String {
    use sha2::{Digest, Sha256};
    // The normalized request URL includes any path prefix and custom port.
    // Do not expose server names or credentials in file names.
    let scope = Sha256::digest(url.as_str().as_bytes());
    format!("directory-{endpoint}-{scope:x}.json")
}

pub(crate) const DISABLED: &str = "directory-relay-disabled";

fn finish_change(pending: &mut Option<oneshot::Sender<Update>>, update: Update) {
    let Some(tx) = pending.take() else { return };
    let _ = tx.send(update);
}

fn change_message(update: Update) -> String {
    match update {
        Update::DailyLimit { retry_ms } => deskpane_i18n::number_daily(retry_ms.div_ceil(1000)),
        Update::ChangeLimited { retry_ms } => format!(
            "Change limited. Retry in {} seconds.",
            retry_ms.div_ceil(1000)
        ),
        Update::Changed(number) => format!("New number {}", number.digits()),
        Update::ChangeFailed => "Number unchanged. Please wait a moment and try again.".into(),
        Update::None => "Change unconfirmed. Check the current number.".into(),
    }
}

pub(crate) type ChangeReply = std::pin::Pin<Box<dyn std::future::Future<Output = String> + Send>>;
type Click = (tokio::time::Instant, oneshot::Sender<Update>);
type ChangeSlot = Arc<std::sync::Mutex<Option<oneshot::Sender<Click>>>>;

// Snapshot writes run to completion. Check the click again at the last
// boundary before polling HTTP. Ordinary PUTs have no interactive deadline.
async fn send_after_save(
    save: impl std::future::Future<Output = bool>,
    click: Option<(tokio::time::Instant, &oneshot::Sender<Update>)>,
    send: impl std::future::Future<Output = Result<Reply, reqwest::Error>>,
) -> Reply {
    let saved = save.await;
    if click
        .is_some_and(|(until, tx)| !saved || tokio::time::Instant::now() >= until || tx.is_closed())
    {
        // The change was definitely never sent. Complete as a definitive
        // refusal to clear recovery, even if the caller has disappeared.
        return Reply::BadRequest;
    }
    if !saved {
        return Reply::Unavailable(0);
    }
    send.await.unwrap_or(Reply::Unavailable(0))
}

// A creation on LAN stays pending until the first connected report.
fn take_creation(codes: &mut crate::pairing::PairingCodes, connected: bool) -> bool {
    codes.waiting_for_relay = !connected;
    connected && std::mem::take(&mut codes.created)
}

// An ordinary renewal can assign a different number after a long absence.
// Publish the same notice as for a completed local request.
fn publish_number(codes: &mut crate::pairing::PairingCodes, reporter: &Reporter, update: &Update) {
    codes.number = reporter.usable_number();
    codes.number_stale = reporter.stale();
    if matches!(update, Update::Changed(_)) && codes.change != crate::local::NumberChange::Waiting {
        codes.change = crate::local::NumberChange::Changed;
    }
}

pub(crate) async fn run_report<F: std::future::Future<Output = bool>>(
    reporter: &mut Reporter,
    report: Report,
    click: Option<(tokio::time::Instant, &oneshot::Sender<Update>)>,
    persist: impl Fn(Vec<u8>) -> F,
    send: impl std::future::Future<Output = Result<Reply, reqwest::Error>>,
    rt: &HostRuntime,
) -> (Update, bool) {
    // The durable snapshot must anticipate a crash after dispatch. The live
    // number only becomes uncertain once the HTTP request can actually run.
    rt.codes().number_fetching = true;
    let reply = send_after_save(persist(reporter.snapshot()), click, async {
        publish_number(&mut rt.codes(), reporter, &Update::None);
        send.await
    })
    .await;
    let accepted = !report.change && matches!(reply, Reply::Accepted(_));
    let update = reporter.complete(now(), report, reply);
    {
        let mut codes = rt.codes();
        codes.number_fetching = false;
        codes.number_failed = !accepted;
        publish_number(&mut codes, reporter, &update);
    }
    let saved = persist(reporter.snapshot()).await;
    if !saved {
        tracing::warn!("Could not save directory status");
    }
    (update, saved && accepted)
}

pub(crate) const PUBLIC_DIRECTORY: &str = "https://id.deskpane.app";

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum DirectoryAccess {
    #[default]
    Off,
    AppOnly,
    Public,
}

// Use the same normalized URL for the request, its cache and link eligibility.
pub(crate) fn report_url(base: &str, default_relay: bool) -> Option<(reqwest::Url, DirectoryAccess)> {
    let url = format!("{}/v1/host", base.trim_end_matches('/'));
    let mut parsed = reqwest::Url::parse(&url).ok()?;
    parsed.set_fragment(None);
    if parsed.scheme() != "https"
        && !(parsed.scheme() == "http"
            && matches!(parsed.host_str(), Some("127.0.0.1" | "[::1]")))
    {
        return None;
    }
    let access = if default_relay && parsed.as_str() == format!("{PUBLIC_DIRECTORY}/v1/host") {
        DirectoryAccess::Public
    } else {
        DirectoryAccess::AppOnly
    };
    Some((parsed, access))
}

pub(crate) struct Directory {
    change: ChangeSlot,
    task: tokio::task::JoinHandle<()>,
    runtime: Arc<HostRuntime>,
}
impl Drop for Directory {
    fn drop(&mut self) {
        self.task.abort();
        let mut codes = self.runtime.codes();
        codes.number = None;
        codes.directory = DirectoryAccess::Off;
    }
}
impl Directory {
    pub fn change(&self) -> ChangeReply {
        let reply = self.change_update();
        Box::pin(async move { change_message(reply.await) })
    }
    pub fn change_update(&self) -> impl std::future::Future<Output = Update> + Send + 'static {
        let (tx, rx) = oneshot::channel();
        let until = tokio::time::Instant::now() + Duration::from_secs(45);
        let idle = self.change.lock().unwrap().take();
        let started = idle.is_some_and(|slot| slot.send((until, tx)).is_ok());
        Box::pin(async move {
            if started {
                if let Ok(Ok(answer)) = tokio::time::timeout_at(until, rx).await {
                    return answer;
                }
            }
            Update::None
        })
    }
    pub fn start(
        runtime: Arc<HostRuntime>,
        endpoint: Endpoint,
        key: SecretKey,
        base: String,
        default_relay: bool,
    ) -> Option<Self> {
        let (url, access) = report_url(&base, default_relay)?;
        let client = client().ok()?;
        let path = runtime
            .store
            .dir()
            .join(snapshot_name(endpoint.id(), &url));
        runtime.codes().directory = access;
        let change = ChangeSlot::default();
        let idle = change.clone();
        let rt = runtime.clone();
        let task = tokio::spawn(async move {
            let mut reporter = tokio::fs::read(&path)
                .await
                .ok()
                .and_then(|data| Reporter::restore(&data))
                .unwrap_or_default();
            let marker = rt.store.dir().join(DISABLED);
            let mut reenabled = tokio::fs::try_exists(&marker).await.unwrap_or(false);
            let mut marker_present = reenabled;
            let mut pending = None;
            let mut timer = tokio::time::interval(Duration::from_secs(1));
            timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                // Publish a single opportunity only while idle. A click during
                // HTTP or snapshot I/O must never run after the request ends.
                let (slot, mut rx) = oneshot::channel();
                *idle.lock().unwrap() = Some(slot);
                let request = tokio::select! {
                    _ = timer.tick() => {
                        idle.lock().unwrap().take();
                        rx.try_recv().ok()
                    },
                    result = &mut rx => result.ok(),
                };
                let relay = endpoint.addr().relay_urls().next().map(ToString::to_string);
                // The isolated test relay speaks HTTP. The directory only
                // accepts HTTPS records. Keep the actual port and key.
                #[cfg(test)]
                let relay = relay.map(|r| r.replacen("http://127.0.0.1:", "https://127.0.0.1:", 1));
                let resumed = std::mem::take(&mut reenabled);
                let observed = reporter.observe(now(), relay.as_deref(), resumed);
                if resumed || observed != Update::None {
                    if !save(&path, &reporter).await {
                        tracing::warn!("Could not save directory status");
                    }
                    if observed != Update::None {
                        finish_change(&mut pending, observed);
                    }
                }
                let (active, created) = {
                    let mut codes = rt.codes();
                    codes.host.tick(now());
                    publish_number(&mut codes, &reporter, &Update::None);
                    (
                        codes.host.attempts().is_some(),
                        take_creation(&mut codes, relay.is_some()),
                    )
                };
                let time = now();
                let deadline = request.as_ref().map(|(until, _)| *until);
                if let Some((until, tx)) = request {
                    if let Some(limit) = reporter.daily_limit(time) {
                        let _ = tx.send(limit);
                        continue;
                    }
                    if tx.is_closed()
                        || tokio::time::Instant::now() >= until
                        || !reporter.change(time)
                    {
                        let _ = tx.send(Update::ChangeFailed);
                        continue;
                    }
                    pending = Some(tx);
                }
                let Some(mut report) = reporter.poll(time, &key, active, created) else {
                    continue;
                };
                let click = deadline.zip(pending.as_ref()).filter(|_| report.change);
                let send = put(&client, url.as_str(), std::mem::take(&mut report.body));
                let (update, durable_put) = run_report(
                    &mut reporter,
                    report,
                    click,
                    |data| save_bytes(&path, data),
                    send,
                    &rt,
                )
                .await;
                if marker_present && durable_put {
                    let _ = tokio::fs::remove_file(&marker).await;
                    marker_present = false;
                }
                finish_change(&mut pending, update);
            }
        });
        Some(Self {
            change,
            task,
            runtime,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use deskpane_code::Number;
    const RELAY: &str = "https://relay.example.org/";
    fn t(ms: u64) -> Time {
        Time {
            mono_ms: ms,
            unix_ms: ms,
        }
    }
    #[test]
    fn creating_on_lan_preserves_the_first_report_until_the_relay_connects() {
        let mut codes = crate::pairing::PairingCodes::default();
        codes.created = true;
        let key = SecretKey::generate();
        let mut reporter = Reporter::default();
        assert!(!take_creation(&mut codes, false));
        assert!(codes.created && codes.waiting_for_relay);
        reporter.observe(t(1000), Some(RELAY), false);
        let created = take_creation(&mut codes, true);
        assert!(reporter.poll(t(1000), &key, false, created).is_some());
        assert!(!take_creation(&mut codes, true));
    }

    #[test]
    fn snapshot_scope_uses_normalized_request_url_and_endpoint() {
        let id = SecretKey::generate().public();
        let name = |url: &str| snapshot_name(id, &url.parse().unwrap());
        let a = name("https://example.org/v1/host");
        assert_eq!(a, name("https://EXAMPLE.org:443/v1/host"));
        assert_ne!(a, name("https://example.org/b/v1/host"));
        assert_ne!(a, name("https://example.org:444/v1/host"));
        assert_ne!(
            a,
            snapshot_name(
                SecretKey::generate().public(),
                &"https://example.org/v1/host".parse().unwrap()
            )
        );
    }
    fn ready(key: &SecretKey) -> Reporter {
        let mut r = Reporter::default();
        r.observe(t(0), Some(RELAY), false);
        let report = r.poll(t(0), key, true, true).unwrap();
        r.complete(
            t(0),
            report,
            Reply::Accepted(Number::canonical("482913053").unwrap()),
        );
        r
    }
    #[tokio::test]
    async fn oversized_reply_preserves_delay() {
        for (header, bytes, delay) in [
            ("Retry-After: 120\r\n", 4097, 120_000),
            ("", 4097, 15_000),
            ("Retry-After: 90\r\n", 2, 90_000),
        ] {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let socket = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
                .await
                .unwrap();
            let url = format!("http://{}/v1/host", socket.local_addr().unwrap());
            let server = tokio::spawn(async move {
                let (mut s, _) = socket.accept().await.unwrap();
                let mut data = [0; 1024];
                let _ = s.read(&mut data).await.unwrap();
                s.write_all(
                    format!("HTTP/1.1 429 Limited\r\nContent-Length: 4097\r\n{header}\r\n")
                        .as_bytes(),
                )
                .await
                .unwrap();
                s.write_all(&[b' '; 4097][..bytes]).await.unwrap();
            });
            let key = SecretKey::generate();
            let mut r = Reporter::default();
            r.observe(t(0), Some(RELAY), false);
            let mut report = r.poll(t(0), &key, true, true).unwrap();
            let reply = put(&client().unwrap(), &url, std::mem::take(&mut report.body))
                .await
                .unwrap();
            server.await.unwrap();
            assert_eq!(reply, Reply::Unavailable(delay));
            r.complete(t(0), report, reply);
            assert!(r.poll(t(delay - 1), &key, true, true).is_none());
            assert!(r.poll(t(delay), &key, true, true).is_some());
        }
    }
    #[test]
    fn one_click_gets_one_answer_even_on_clock_or_conflict() {
        for (reply, expected) in [
            (
                Reply::Clock(100),
                "Number unchanged. Please wait a moment and try again.",
            ),
            (
                Reply::Conflict(100),
                "Number unchanged. Please wait a moment and try again.",
            ),
            (
                Reply::Limited(120_000),
                "Change limited. Retry in 120 seconds.",
            ),
            (
                Reply::Accepted(Number::canonical("100000006").unwrap()),
                "New number 100000006",
            ),
        ] {
            let key = SecretKey::generate();
            let mut r = ready(&key);
            let (tx, mut rx) = oneshot::channel();
            let mut pending = Some(tx);
            assert!(r.change(t(1)));
            let report = r.poll(t(1), &key, false, false).unwrap();
            finish_change(&mut pending, r.complete(t(1), report, reply));
            assert_eq!(change_message(rx.try_recv().unwrap()), expected);
            assert!(pending.is_none());
            assert!(r.poll(t(1001), &key, false, false).is_none());
        }
    }
    #[test]
    fn renewal_after_a_long_absence_shows_only_an_actual_number_change() {
        for days in [179u64, 181, 364, 366] {
            for reallocated in [false, true] {
                let key = SecretKey::generate();
                let mut reporter = Reporter::restore(&ready(&key).snapshot()).unwrap();
                let time = t(days * 86_400_000);
                reporter.observe(time, Some(RELAY), false);
                let report = reporter.poll(time, &key, true, true).unwrap();
                assert!(!report.change);
                let changed = days >= 365 && reallocated;
                let result =
                    Number::canonical(if changed { "100000006" } else { "482913053" }).unwrap();
                let update = reporter.complete(time, report, Reply::Accepted(result));
                let mut codes = crate::pairing::PairingCodes::default();
                publish_number(&mut codes, &reporter, &update);
                assert_eq!(codes.number, Some(result));
                let panel = crate::local::AccessPanel {
                    number: Some(result.grouped()),
                    change: codes.number_change(),
                    ..Default::default()
                };
                assert_eq!(panel.result().is_some(), changed);
                if changed {
                    assert!(panel.result().unwrap().contains(&result.grouped()));
                }
            }
        }
    }

    #[test]
    fn only_explicit_reenable_reports_again() {
        let key = SecretKey::generate();
        let snapshot = ready(&key).snapshot();
        let mut r = Reporter::restore(&snapshot).unwrap();
        r.observe(t(1), Some(RELAY), false);
        assert!(r.poll(t(1), &key, false, false).is_none());
        r.observe(t(2), None, false);
        assert!(r.poll(t(2), &key, true, true).is_none());
        let mut restored = Reporter::restore(&r.snapshot()).unwrap();
        restored.observe(t(3), Some(RELAY), true);
        assert!(restored.poll(t(3), &key, false, false).is_some());
    }
    #[tokio::test]
    async fn slow_snapshot_cancels_unsent_click_but_not_put() {
        for mode in ["deadline", "closed", "put"] {
            let (tx, rx) = oneshot::channel::<Update>();
            let deadline = tokio::time::Instant::now() + Duration::from_millis(20);
            let (release, wait) = oneshot::channel();
            let sent = std::cell::Cell::new(false);
            let attempt = send_after_save(
                async { wait.await.is_ok() },
                (mode != "put").then_some((deadline, &tx)),
                async {
                    sent.set(true);
                    Ok(Reply::Unavailable(0))
                },
            );
            let stall = async {
                if mode == "closed" {
                    drop(rx);
                } else {
                    tokio::time::sleep_until(deadline).await;
                }
                release.send(()).unwrap();
            };
            let (reply, _) = tokio::join!(attempt, stall);
            assert_eq!(sent.get(), mode == "put");
            assert_eq!(reply == Reply::BadRequest, mode != "put");
        }
    }
    #[tokio::test]
    async fn unsent_change_keeps_number_but_lost_reply_hides_it() {
        let key = SecretKey::generate();
        let mut reporter = ready(&key);
        let old = reporter.usable_number().unwrap();
        let (tx, _rx) = oneshot::channel();
        let until = tokio::time::Instant::now() + Duration::from_secs(45);
        for saved in [false, true] {
            assert!(reporter.change(t(1)));
            let report = reporter.poll(t(1), &key, false, false).unwrap();
            let sent = std::cell::Cell::new(false);
            let reply = send_after_save(async { saved }, Some((until, &tx)), async {
                sent.set(true);
                Ok(Reply::Unavailable(0))
            })
            .await;
            assert_eq!(sent.get(), saved);
            let result = reporter.complete(t(1), report, reply);
            if saved {
                assert_eq!(result, Update::None);
                assert!(reporter.usable_number().is_none());
            } else {
                assert_eq!(result, Update::ChangeFailed);
                assert_eq!(reporter.usable_number(), Some(old));
            }
        }
        assert_eq!(
            send_after_save(async { false }, None, async { panic!("unexpected PUT") }).await,
            Reply::Unavailable(0)
        );
    }
}
