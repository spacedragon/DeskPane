use crate::session::HostRuntime;
use deskpane_host_core::{
    directory::{Reply, Reporter, Update},
    Time,
};
use deskpane_iroh::{Endpoint, SecretKey};
use std::{
    path::Path,
    sync::{Arc, OnceLock},
    time::{Duration, Instant, SystemTime},
};
use tokio::sync::{mpsc, oneshot};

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

pub(crate) async fn put(client: &reqwest::Client, url: &str, body: Vec<u8>) -> Result<Reply, reqwest::Error> {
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
        .and_then(|s| s.parse().ok());
    let mut data = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        if chunk.len() > 4096 - data.len() {
            return Ok(Reply::Unavailable(0));
        }
        data.extend_from_slice(&chunk);
    }
    Ok(Reply::parse(response.status().as_u16(), &data, retry))
}

pub(crate) async fn save(path: &Path, reporter: &Reporter) -> bool {
    let path = path.to_owned();
    let data = reporter.snapshot();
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

pub(crate) struct Directory {
    change: mpsc::Sender<oneshot::Sender<String>>,
    task: tokio::task::JoinHandle<()>,
    runtime: Arc<HostRuntime>,
}
impl Drop for Directory {
    fn drop(&mut self) {
        self.task.abort();
        self.runtime.pairing_codes.lock().unwrap().number = None;
    }
}
impl Directory {
    pub async fn change(&self) -> String {
        let (tx, rx) = oneshot::channel();
        if self.change.try_send(tx).is_ok() {
            if let Ok(Ok(answer)) = tokio::time::timeout(Duration::from_secs(25), rx).await {
                return answer;
            }
        }
        "Number change unavailable. Check the current number.".into()
    }
    pub fn start(
        runtime: Arc<HostRuntime>,
        endpoint: Endpoint,
        key: SecretKey,
        base: String,
    ) -> Option<Self> {
        let url = format!("{}/v1/host", base.trim_end_matches('/'));
        let parsed = reqwest::Url::parse(&url).ok()?;
        if parsed.scheme() != "https"
            && !(parsed.scheme() == "http"
                && matches!(parsed.host_str(), Some("127.0.0.1" | "[::1]")))
        {
            return None;
        }
        let client = client().ok()?;
        let path = runtime
            .store
            .dir()
            .join(format!("directory-{}.json", endpoint.id()));
        let (change, mut rx) = mpsc::channel::<oneshot::Sender<String>>(1);
        let rt = runtime.clone();
        let task = tokio::spawn(async move {
            let mut reporter = tokio::fs::read(&path)
                .await
                .ok()
                .and_then(|data| Reporter::restore(&data))
                .unwrap_or_default();
            let mut timer = tokio::time::interval(Duration::from_secs(1));
            timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                let request = tokio::select! {
                    _ = timer.tick() => None,
                    Some(tx) = rx.recv() => Some(tx),
                };
                let relay = endpoint.addr().relay_urls().next().map(ToString::to_string);
                reporter.observe(now(), relay.as_deref(), false);
                let (active, created) = {
                    let mut codes = rt.pairing_codes.lock().unwrap();
                    codes.host.tick(now());
                    codes.number = (!reporter.stale()).then(|| reporter.number()).flatten();
                    (
                        codes.host.attempts().is_some(),
                        std::mem::take(&mut codes.created),
                    )
                };
                let old = reporter.number();
                let time = now();
                if let Some(tx) = &request {
                    if tx.is_closed() || !reporter.change(time) {
                        let _ = request.unwrap().send("Cannot change number now.".into());
                        continue;
                    }
                }
                let Some(mut report) = reporter.poll(time, &key, active, created) else {
                    continue;
                };
                if reporter.stale() {
                    rt.pairing_codes.lock().unwrap().number = None;
                }
                let reply = if save(&path, &reporter).await {
                    put(&client, &url, std::mem::take(&mut report.body))
                        .await
                        .unwrap_or(Reply::Unavailable(0))
                } else {
                    Reply::Unavailable(0)
                };
                let update = reporter.complete(now(), report, reply);
                if !save(&path, &reporter).await {
                    tracing::warn!("Could not save directory status");
                }
                let number = (!reporter.stale()).then(|| reporter.number()).flatten();
                if let Some(tx) = request {
                    let message = match update {
                        Update::ChangeLimited { retry_ms } => format!(
                            "Change limited. Retry in {} seconds.",
                            retry_ms.div_ceil(1000)
                        ),
                        _ if number.is_some() && number != old => {
                            format!("New number {}", number.as_ref().unwrap().digits())
                        }
                        _ => "Change unconfirmed. Check the current number.".into(),
                    };
                    rt.pairing_codes.lock().unwrap().number = number;
                    let _ = tx.send(message);
                } else {
                    rt.pairing_codes.lock().unwrap().number = number;
                }
            }
        });
        Some(Self {
            change,
            task,
            runtime,
        })
    }
}
