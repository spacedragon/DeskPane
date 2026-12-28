//! Windows Host only. Keep the relay URL (and TLS identity) intact. Prefer
//! iroh's answers, including a single working family, to a system lookup.
use deskpane_iroh::iroh::{
    dns::{BoxIter, DnsError, DnsResolver, Resolver, TxtRecordData, DNS_TIMEOUT},
    RelayMode,
};
use std::{
    collections::HashMap,
    future::Future,
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, ToSocketAddrs},
    pin::Pin,
    sync::{Arc, Mutex, OnceLock},
    time::Duration,
};
use tokio::{
    sync::{watch, Semaphore},
    time::Instant,
};

type Lookup<T> = Pin<Box<dyn Future<Output = Result<BoxIter<T>, DnsError>> + Send>>;
type SystemLookup = fn(&str) -> io::Result<Vec<IpAddr>>;

// Both stages fit inside iroh's 3s probe, including its stagger and time for TLS.
const PRIMARY: Duration = Duration::from_millis(1200);
const SYSTEM: Duration = Duration::from_millis(700);

pub(super) fn resolver(mode: &RelayMode, loopback: bool) -> Option<DnsResolver> {
    if loopback || !matches!(mode, RelayMode::Default) {
        return None;
    }
    let names = mode
        .relay_map()
        .urls::<Vec<_>>()
        .into_iter()
        .filter_map(|url| url.domain().map(normalize));
    Some(DnsResolver::custom(RelayDns::new(
        names,
        DnsResolver::new(),
        |host| {
            (host, 0)
                .to_socket_addrs()
                .map(|addrs| addrs.map(|a| a.ip()).collect())
        },
    )))
}

fn normalize(name: &str) -> String {
    name.strip_suffix('.').unwrap_or(name).to_ascii_lowercase()
}

struct RelayDns {
    primary: DnsResolver,
    names: HashMap<String, Mutex<Option<Arc<Round>>>>,
    system: SystemLookup,
    permits: Arc<Semaphore>,
}

impl std::fmt::Debug for RelayDns {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("RelayDns")
    }
}

// Share a short round across QAD, HTTPS retries and the relay dial.
struct Round {
    start: Instant,
    v4: watch::Receiver<Option<Answer>>,
    v6: watch::Receiver<Option<Answer>>,
    system: OnceLock<watch::Receiver<Option<Vec<IpAddr>>>>,
}

impl RelayDns {
    fn new(
        names: impl Iterator<Item = String>,
        primary: DnsResolver,
        system: SystemLookup,
    ) -> Self {
        let names: HashMap<_, _> = names.map(|name| (name, Mutex::new(None))).collect();
        Self {
            primary,
            permits: Arc::new(Semaphore::new(names.len())),
            names,
            system,
        }
    }

    fn round(&self, host: &str) -> Option<Arc<Round>> {
        let mut slot = self.names.get(&normalize(host))?.lock().unwrap();
        if let Some(r) = slot.as_ref() {
            if r.start.elapsed() < DNS_TIMEOUT {
                return Some(r.clone());
            }
        }
        let r = Arc::new(Round::start(self.primary.clone(), host.to_owned()));
        *slot = Some(r.clone());
        Some(r)
    }

    fn lookup<T: Send + 'static>(
        &self,
        host: String,
        pick: fn(IpAddr) -> Option<T>,
        v4: bool,
    ) -> Lookup<T> {
        let primary = self.primary.clone();
        let round = self.round(&host);
        let system = self.system;
        let permits = self.permits.clone();
        Box::pin(async move {
            let convert = |a: Vec<IpAddr>| Box::new(a.into_iter().filter_map(pick)) as BoxIter<T>;
            let Some(round) = round else {
                return query(&primary, &host, v4, DNS_TIMEOUT).await.map(convert);
            };
            let first = round.family(v4).await;
            if has_addresses(&first) {
                return first.map(convert);
            }
            let other = round.family(!v4).await;
            // Do not override an explicit NXDOMAIN for the relay name.
            if !has_addresses(&other)
                && ![&first, &other]
                    .iter()
                    .any(|res| matches!(res, Err(DnsError::NxDomain { .. })))
            {
                let mut rx = round
                    .system
                    .get_or_init(|| system_result(permits, system, host))
                    .clone();
                if rx.wait_for(Option::is_some).await.is_ok() {
                    if let Some(ips) = rx.borrow().as_ref() {
                        return Ok(convert(ips.clone()));
                    }
                }
            }
            first.map(convert)
        })
    }
}

fn system_result(
    permits: Arc<Semaphore>,
    system: SystemLookup,
    host: String,
) -> watch::Receiver<Option<Vec<IpAddr>>> {
    // Closing without a value wakes all waiters with the original family result.
    let (tx, rx) = watch::channel(None);
    let Ok(permit) = permits.try_acquire_owned() else {
        return rx;
    };
    // A single waiter being cancelled must not restart getaddrinfo.
    // The blocking call retains its permit even after a timeout.
    let start = Instant::now();
    tokio::spawn(async move {
        let job = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            if start.elapsed() >= SYSTEM {
                return Err(io::ErrorKind::TimedOut.into());
            }
            system(&host)
        });
        if let Ok(Ok(Ok(ips))) = tokio::time::timeout_at(start + SYSTEM, job).await {
            if !ips.is_empty() && start.elapsed() < SYSTEM {
                let _ = tx.send(Some(ips));
            }
        }
    });
    rx
}

type Answer = Result<Vec<IpAddr>, DnsError>;

async fn query(primary: &DnsResolver, host: &str, v4: bool, limit: Duration) -> Answer {
    if v4 {
        primary
            .lookup_ipv4(host, limit)
            .await
            .map(Iterator::collect)
    } else {
        primary
            .lookup_ipv6(host, limit)
            .await
            .map(Iterator::collect)
    }
}

impl Round {
    // A single-family QAD probe can precede HTTPS. Start both families on
    // the same clock so the first one cannot consume the other's budget.
    // Publish each result independently for relay dials racing IPv4 and IPv6.
    fn start(primary: DnsResolver, host: String) -> Self {
        let start = Instant::now();
        let (tx4, v4) = watch::channel(None);
        let (tx6, v6) = watch::channel(None);
        tokio::spawn(async move {
            let lookup = |v4| query(&primary, &host, v4, PRIMARY.saturating_sub(start.elapsed()));
            tokio::join!(
                async {
                    let _ = tx4.send(Some(lookup(true).await));
                },
                async {
                    let _ = tx6.send(Some(lookup(false).await));
                },
            );
        });
        Self {
            start,
            v4,
            v6,
            system: OnceLock::new(),
        }
    }

    async fn family(&self, v4: bool) -> Answer {
        // Clone the original receiver, which has never consumed the one
        // update. A cancelled waiter cannot cancel another caller's lookup.
        let mut rx = if v4 { self.v4.clone() } else { self.v6.clone() };
        let _ = rx.changed().await;
        let value = rx.borrow();
        match value.as_ref() {
            Some(result) => answer(result),
            None => Err(DnsError::NoResponse {
                meta: Default::default(),
            }),
        }
    }
}

fn has_addresses(res: &Answer) -> bool {
    res.as_ref().is_ok_and(|ips| !ips.is_empty())
}

// iroh errors are not Clone. Preserve the distinction between empty,
// timeout and failure when sharing a completed round.
fn answer(res: &Answer) -> Answer {
    match res {
        Ok(ips) => Ok(ips.clone()),
        Err(DnsError::Timeout { .. }) => Err(DnsError::Timeout {
            meta: Default::default(),
        }),
        Err(DnsError::NxDomain { .. }) => Err(DnsError::NxDomain {
            meta: Default::default(),
        }),
        Err(_) => Err(DnsError::NoResponse {
            meta: Default::default(),
        }),
    }
}

impl Resolver for RelayDns {
    fn lookup_ipv4(&self, host: String) -> Lookup<Ipv4Addr> {
        self.lookup(
            host,
            |ip| match ip {
                IpAddr::V4(a) => Some(a),
                _ => None,
            },
            true,
        )
    }

    fn lookup_ipv6(&self, host: String) -> Lookup<Ipv6Addr> {
        self.lookup(
            host,
            |ip| match ip {
                IpAddr::V6(a) => Some(a),
                _ => None,
            },
            false,
        )
    }

    fn lookup_txt(&self, host: String) -> Lookup<TxtRecordData> {
        let primary = self.primary.clone();
        Box::pin(async move {
            primary
                .lookup_txt(host, DNS_TIMEOUT)
                .await
                .map(|it| Box::new(it.collect::<Vec<_>>().into_iter()) as _)
        })
    }

    fn clear_cache(&self) {
        self.primary.clear_cache();
        for slot in self.names.values() {
            *slot.lock().unwrap() = None;
        }
    }

    fn reset(&self) -> Box<dyn Resolver> {
        let mut fresh = Self::new(self.names.keys().cloned(), DnsResolver::new(), self.system);
        fresh.permits = self.permits.clone();
        Box::new(fresh)
    }
}

#[cfg(test)]
mod tests;
