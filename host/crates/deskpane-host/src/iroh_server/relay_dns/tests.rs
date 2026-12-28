use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::time::timeout;

const NAME: &str = "test.invalid";
#[derive(Clone, Copy, Debug)]
enum Reply {
    Address,
    Empty,
    Timeout,
    Error,
    Negative,
    Pending,
    Delayed,
}

#[derive(Debug)]
struct Stub(Reply, Reply);
fn reply<T: Send + 'static>(kind: Reply, addr: T) -> Lookup<T> {
    Box::pin(async move {
        let values = match kind {
            Reply::Address => vec![addr],
            Reply::Delayed => {
                tokio::time::sleep(Duration::from_millis(50)).await;
                vec![addr]
            }
            Reply::Empty => vec![],
            Reply::Timeout => {
                return Err(DnsError::Timeout {
                    meta: Default::default(),
                })
            }
            Reply::Error => {
                return Err(DnsError::NoResponse {
                    meta: Default::default(),
                })
            }
            Reply::Negative => {
                return Err(DnsError::NxDomain {
                    meta: Default::default(),
                })
            }
            Reply::Pending => std::future::pending().await,
        };
        Ok(Box::new(values.into_iter()) as _)
    })
}

impl Resolver for Stub {
    fn lookup_ipv4(&self, _: String) -> Lookup<Ipv4Addr> {
        reply(self.0, Ipv4Addr::LOCALHOST)
    }

    fn lookup_ipv6(&self, _: String) -> Lookup<Ipv6Addr> {
        reply(self.1, Ipv6Addr::LOCALHOST)
    }

    fn lookup_txt(&self, _: String) -> Lookup<TxtRecordData> {
        Box::pin(async { Ok(Box::new(std::iter::empty()) as _) })
    }

    fn clear_cache(&self) {}

    fn reset(&self) -> Box<dyn Resolver> {
        Box::new(Self(self.0, self.1))
    }
}

fn wrap(v4: Reply, v6: Reply, os: SystemLookup) -> DnsResolver {
    DnsResolver::custom(RelayDns::new(
        std::iter::once(NAME.into()),
        DnsResolver::custom(Stub(v4, v6)),
        os,
    ))
}

async fn get(dns: &DnsResolver) -> Answer {
    dns.lookup_ipv4_ipv6_staggered(NAME, DNS_TIMEOUT, &[5, 10, 20])
        .await
        .map(|v| v.collect())
        .map_err(|_| DnsError::NoResponse {
            meta: Default::default(),
        })
}

fn local(_: &str) -> io::Result<Vec<IpAddr>> {
    Ok(vec![Ipv4Addr::LOCALHOST.into(), Ipv6Addr::LOCALHOST.into()])
}

fn forbidden(_: &str) -> io::Result<Vec<IpAddr>> {
    panic!("unexpected system lookup")
}

#[tokio::test]
async fn baseline_empty_and_one_error_one_empty_are_successful_empty_lists() {
    for a in [Reply::Empty, Reply::Error, Reply::Timeout] {
        let dns = DnsResolver::custom(Stub(a, Reply::Empty));
        assert!(get(&dns).await.unwrap().is_empty());
        assert_eq!(
            get(&wrap(a, Reply::Empty, local)).await.unwrap(),
            local("").unwrap()
        );
    }
}

#[tokio::test]
async fn native_success_wins_without_supplementing_the_other_family() {
    static CALLS: AtomicUsize = AtomicUsize::new(0);
    for (a, b, len) in [
        (Reply::Address, Reply::Empty, 1),
        (Reply::Empty, Reply::Address, 1),
        (Reply::Address, Reply::Address, 2),
        (Reply::Error, Reply::Address, 1),
    ] {
        let dns = wrap(a, b, |n| {
            CALLS.fetch_add(1, Ordering::SeqCst);
            local(n)
        });
        assert_eq!(get(&dns).await.unwrap().len(), len);
    }
    assert_eq!(CALLS.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn slow_primary_is_bounded_and_other_family_does_not_block_dial() {
    let dns = wrap(Reply::Pending, Reply::Empty, local);
    let recovered = timeout(Duration::from_secs(2), get(&dns))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(recovered, local("").unwrap());
    let dns = wrap(Reply::Address, Reply::Pending, forbidden);
    assert_eq!(
        timeout(
            Duration::from_millis(100),
            dns.lookup_ipv4(NAME, DNS_TIMEOUT)
        )
        .await
        .unwrap()
        .unwrap()
        .count(),
        1
    );
}

#[tokio::test]
async fn single_family_probe_preserves_the_other_family_after_timeout() {
    static CALLS: AtomicUsize = AtomicUsize::new(0);
    async fn check(slow_v4: bool) {
        let (a, aaaa, expected) = if slow_v4 {
            (
                Reply::Pending,
                Reply::Delayed,
                IpAddr::V6(Ipv6Addr::LOCALHOST),
            )
        } else {
            (
                Reply::Delayed,
                Reply::Pending,
                IpAddr::V4(Ipv4Addr::LOCALHOST),
            )
        };
        let dns = wrap(a, aaaa, |_| {
            CALLS.fetch_add(1, Ordering::SeqCst);
            Err(io::ErrorKind::NotFound.into())
        });
        // A single-family QAD query starts the round. No other caller
        // drives the healthy family until the first one has timed out.
        let probe = if slow_v4 {
            dns.lookup_ipv4(NAME, DNS_TIMEOUT).await.map(|a| a.count())
        } else {
            dns.lookup_ipv6(NAME, DNS_TIMEOUT).await.map(|a| a.count())
        };
        assert!(matches!(probe, Err(DnsError::Timeout { .. })));
        for _ in 0..2 {
            assert_eq!(get(&dns).await.unwrap(), vec![expected]);
        }
    }
    tokio::join!(check(true), check(false));
    assert_eq!(CALLS.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn one_system_call_per_burst_and_clear_cache_allows_retry() {
    static CALLS: AtomicUsize = AtomicUsize::new(0);
    let dns = wrap(Reply::Empty, Reply::Error, |_| {
        CALLS.fetch_add(1, Ordering::SeqCst);
        Ok(vec![Ipv6Addr::LOCALHOST.into()])
    });
    let mut tasks = tokio::task::JoinSet::new();
    for _ in 0..48 {
        let dns = dns.clone();
        tasks.spawn(async move {
            assert_eq!(
                get(&dns).await.unwrap(),
                vec![IpAddr::V6(Ipv6Addr::LOCALHOST)]
            );
        });
    }
    while let Some(res) = tasks.join_next().await {
        res.unwrap();
    }
    assert_eq!(CALLS.load(Ordering::SeqCst), 1);
    dns.clear_cache();
    assert_eq!(get(&dns).await.unwrap().len(), 1);
    assert_eq!(CALLS.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn authoritative_negative_unrelated_name_and_txt_do_not_use_system() {
    static CALLS: AtomicUsize = AtomicUsize::new(0);
    let dns = wrap(Reply::Negative, Reply::Empty, |host| {
        CALLS.fetch_add(1, Ordering::SeqCst);
        local(host)
    });
    assert!(matches!(
        dns.lookup_ipv4(NAME, DNS_TIMEOUT).await,
        Err(DnsError::NxDomain { .. })
    ));
    assert_eq!(
        dns.lookup_ipv6("else.invalid", DNS_TIMEOUT)
            .await
            .unwrap()
            .count(),
        0
    );
    assert_eq!(dns.lookup_txt(NAME, DNS_TIMEOUT).await.unwrap().count(), 0);
    assert_eq!(CALLS.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn only_default_relays_outside_loopback_install_the_adapter() {
    for mode in [
        RelayMode::Disabled,
        RelayMode::Staging,
        RelayMode::Custom(RelayMode::Default.relay_map()),
    ] {
        assert!(resolver(&mode, false).is_none());
    }
    assert!(resolver(&RelayMode::Default, true).is_none());
    let _ = deskpane_iroh::Endpoint::builder(deskpane_iroh::iroh::endpoint::presets::Minimal)
        .dns_resolver(resolver(&RelayMode::Default, false).unwrap());
}

#[tokio::test]
async fn unsuccessful_system_preserves_empty_timeout_and_error() {
    for os in [(|_: &str| Ok(vec![])) as SystemLookup, |_| {
        Err(io::ErrorKind::Other.into())
    }] {
        let dns = wrap(Reply::Timeout, Reply::Error, os);
        assert!(matches!(
            dns.lookup_ipv4(NAME, DNS_TIMEOUT).await,
            Err(DnsError::Timeout { .. })
        ));
        assert!(matches!(
            dns.lookup_ipv6(NAME, DNS_TIMEOUT).await,
            Err(DnsError::NoResponse { .. })
        ));
        assert!(get(&wrap(Reply::Empty, Reply::Empty, os))
            .await
            .unwrap()
            .is_empty());
    }
}

#[tokio::test]
async fn cancellation_before_fallback_starts_no_system_lookup() {
    static CALLS: AtomicUsize = AtomicUsize::new(0);
    let dns = wrap(Reply::Pending, Reply::Pending, |host| {
        CALLS.fetch_add(1, Ordering::SeqCst);
        local(host)
    });
    assert!(timeout(Duration::from_millis(20), get(&dns)).await.is_err());
    assert_eq!(CALLS.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn cancelled_waiter_does_not_launch_a_second_system_call() {
    static STARTED: tokio::sync::Notify = tokio::sync::Notify::const_new();
    static CALLS: AtomicUsize = AtomicUsize::new(0);
    static RELEASE: std::sync::Mutex<Option<std::sync::mpsc::Receiver<()>>> =
        std::sync::Mutex::new(None);
    let (tx, rx) = std::sync::mpsc::channel();
    *RELEASE.lock().unwrap() = Some(rx);
    let dns = wrap(Reply::Empty, Reply::Empty, |host| {
        CALLS.fetch_add(1, Ordering::SeqCst);
        STARTED.notify_one();
        RELEASE
            .lock()
            .unwrap()
            .take()
            .unwrap()
            .recv_timeout(Duration::from_secs(2))
            .unwrap();
        local(host)
    });
    let clone = dns.clone();
    let first = tokio::spawn(async move { get(&clone).await });
    timeout(Duration::from_secs(1), STARTED.notified())
        .await
        .unwrap();
    first.abort();
    assert!(first.await.unwrap_err().is_cancelled());
    tx.send(()).unwrap();
    assert_eq!(get(&dns).await.unwrap().len(), 2);
    assert_eq!(CALLS.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn timeout_discards_late_results_and_bounds_workers_across_cache_clears() {
    static RELEASE: std::sync::Mutex<Option<std::sync::mpsc::Receiver<()>>> =
        std::sync::Mutex::new(None);
    static CALLS: AtomicUsize = AtomicUsize::new(0);
    let (tx, rx) = std::sync::mpsc::channel();
    *RELEASE.lock().unwrap() = Some(rx);
    let dns = wrap(Reply::Empty, Reply::Empty, |host| {
        CALLS.fetch_add(1, Ordering::SeqCst);
        RELEASE
            .lock()
            .unwrap()
            .take()
            .unwrap()
            .recv_timeout(Duration::from_secs(3))
            .unwrap();
        local(host)
    });
    assert!(timeout(Duration::from_secs(2), get(&dns))
        .await
        .unwrap()
        .unwrap()
        .is_empty());
    dns.clear_cache();
    assert!(get(&dns).await.unwrap().is_empty());
    assert_eq!(CALLS.load(Ordering::SeqCst), 1);
    tx.send(()).unwrap();
    assert!(get(&dns).await.unwrap().is_empty());
}

#[tokio::test]
async fn clear_or_reset_drops_the_completed_system_result() {
    let dns = RelayDns::new(
        std::iter::once(NAME.into()),
        DnsResolver::custom(Stub(Reply::Empty, Reply::Error)),
        local,
    );
    let a = dns.round(NAME).unwrap();
    assert!(Arc::ptr_eq(&a, &dns.round("TEST.invalid.").unwrap()));
    dns.clear_cache();
    assert!(!Arc::ptr_eq(&a, &dns.round(NAME).unwrap()));
    assert!(dns.round("unrelated.invalid").is_none());
    let fresh = dns.reset();
    assert_eq!(format!("{fresh:?}"), "RelayDns");
}
