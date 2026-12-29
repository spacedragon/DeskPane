//! Limits for TCP connections until they have shown a valid token. Nobody can
//! keep the Host from a paired device by opening many of them: at a limit a new
//! one takes the place of the oldest that still waits.
use std::{
    collections::HashMap,
    future::Future,
    io,
    net::{IpAddr, Ipv6Addr},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{sync::oneshot, time::Instant};

/// Well below the 256 open files that some systems allow a program.
const TOTAL: usize = 128;
/// Several devices can share one address, behind a router or a relay, and each
/// opens a few connections at a time.
const PER_SOURCE: usize = 48;
/// For the TLS handshake. As over QUIC, the first message has as long again.
pub(crate) const HANDSHAKE: Duration = Duration::from_secs(10);
/// After an error of the listener, twice as long each time.
const PAUSE: (Duration, Duration) = (Duration::from_millis(50), Duration::from_secs(1));
const REPORT: Duration = Duration::from_secs(60);

#[derive(Clone, Default)]
pub(crate) struct Arrivals(Arc<Mutex<List>>);

#[derive(Default)]
struct List {
    next: u64,
    /// The oldest first.
    waiting: Vec<Waiting>,
    closed: Report,
    failed: Report,
}

struct Waiting {
    id: u64,
    source: IpAddr,
    kept: bool,
    close: oneshot::Sender<()>,
}

/// The place of one connection. It is free again when this is dropped.
pub(crate) struct Arrival {
    pub(crate) ip: IpAddr,
    id: u64,
    list: Arrivals,
}

/// Whoever has one address of IPv6 has the 64 bits after the network as well.
fn source(ip: IpAddr) -> IpAddr {
    match ip.to_canonical() {
        IpAddr::V6(ip) => Ipv6Addr::from_bits(ip.to_bits() >> 64 << 64).into(),
        ip => ip,
    }
}

impl Arrivals {
    /// The second value is ready when this connection has to end for another.
    /// `None` if there is no place, because all the others are in use.
    pub(crate) fn enter(&self, ip: IpAddr) -> Option<(Arrival, impl Future<Output = ()> + use<>)> {
        let ip = ip.to_canonical();
        let source = source(ip);
        let mut list = self.0.lock().unwrap();
        let same = list.waiting.iter().filter(|w| w.source == source).count();
        if same >= PER_SOURCE || list.waiting.len() >= TOTAL {
            let from = if same >= PER_SOURCE { Some(source) } else { list.crowded() };
            let oldest = list.waiting.iter().position(|w| !w.kept && Some(w.source) == from);
            if let Some(count) = list.closed.add() {
                tracing::warn!(count, "closed connections that never signed in, too many are open");
            }
            let _ = list.waiting.remove(oldest?).close.send(());
        }
        let (close, closed) = oneshot::channel();
        let id = list.next;
        list.next += 1;
        list.waiting.push(Waiting { id, source, kept: false, close });
        let closed = async move {
            // Without a word it has signed in, and nobody may close it here.
            if closed.await.is_err() {
                std::future::pending().await
            }
        };
        Some((Arrival { ip, id, list: self.clone() }, closed))
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.0.lock().unwrap().waiting.len()
    }
}

impl List {
    /// The source with the most connections that can be closed.
    fn crowded(&self) -> Option<IpAddr> {
        let mut counts = HashMap::new();
        for w in self.waiting.iter().filter(|w| !w.kept) {
            *counts.entry(w.source).or_insert(0) += 1;
        }
        let most = counts.values().max()?;
        self.waiting.iter().map(|w| w.source).find(|source| counts.get(source) == Some(most))
    }
}

impl Arrival {
    /// It has shown a valid token and no longer counts. `false` if another
    /// already has its place. Then it must end without starting anything.
    #[must_use]
    pub(crate) fn admitted(&self) -> bool {
        self.leave()
    }

    /// It pairs right now. It still counts, but nobody takes its place.
    /// `false` as above.
    #[must_use]
    pub(crate) fn keep(&self) -> bool {
        let mut list = self.list.0.lock().unwrap();
        let place = list.waiting.iter_mut().find(|w| w.id == self.id);
        place.map(|w| w.kept = true).is_some()
    }

    fn leave(&self) -> bool {
        let mut list = self.list.0.lock().unwrap();
        let place = list.waiting.iter().position(|w| w.id == self.id);
        place.map(|i| list.waiting.remove(i)).is_some()
    }

    pub(crate) fn failed(&self, why: impl std::fmt::Display) {
        if let Some(count) = self.list.0.lock().unwrap().failed.add() {
            tracing::warn!(ip = %self.ip, count, "TCP connection refused before signing in: {why}");
        }
    }
}

impl Drop for Arrival {
    fn drop(&mut self) {
        self.leave();
    }
}

/// Something that others can cause as often as they like is only logged once in
/// a while, with the number of times.
#[derive(Default)]
struct Report {
    at: Option<Instant>,
    count: u64,
}

impl Report {
    fn add(&mut self) -> Option<u64> {
        self.count += 1;
        if self.at.is_some_and(|at| at.elapsed() < REPORT) {
            return None;
        }
        self.at = Some(Instant::now());
        Some(std::mem::take(&mut self.count))
    }
}

/// Accepts connections, and waits a little after an error. It would come back
/// at once, for example as long as no more files can be opened.
#[derive(Default)]
pub(crate) struct Door {
    pause: Duration,
    errors: Report,
}

impl Door {
    pub(crate) async fn next<T, F: Future<Output = io::Result<T>>>(
        &mut self,
        mut accept: impl FnMut() -> F,
    ) -> T {
        use io::ErrorKind::{ConnectionAborted, ConnectionReset, Interrupted};
        loop {
            match accept().await {
                Ok(connection) => {
                    self.pause = Duration::ZERO;
                    return connection;
                }
                // Only this connection is gone.
                Err(e) if matches!(e.kind(), ConnectionAborted | ConnectionReset | Interrupted) => {
                    tokio::task::yield_now().await;
                }
                Err(e) => {
                    if let Some(count) = self.errors.add() {
                        tracing::error!(count, "TCP accept error: {e}");
                    }
                    self.pause = (self.pause * 2).clamp(PAUSE.0, PAUSE.1);
                    tokio::time::sleep(self.pause).await;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::pin::Pin;

    type Closed = Pin<Box<dyn Future<Output = ()>>>;

    fn enter(list: &Arrivals, ip: &str) -> Option<(Arrival, Closed)> {
        let (arrival, closed) = list.enter(ip.parse().unwrap())?;
        Some((arrival, Box::pin(closed)))
    }

    /// Whether each of them may stay.
    async fn stay(all: &mut [(Arrival, Closed)]) -> Vec<bool> {
        let mut stay = Vec::new();
        for (_, closed) in all {
            stay.push(tokio::select! { biased; () = closed => false, () = async {} => true });
        }
        stay
    }

    #[tokio::test]
    async fn one_source_only_takes_the_places_of_its_own() {
        let list = Arrivals::default();
        let mut other = [enter(&list, "192.0.2.1").unwrap()];
        let mut same: Vec<_> =
            (0..PER_SOURCE).map(|_| enter(&list, "192.0.2.2").unwrap()).collect();
        assert!(stay(&mut same).await.iter().all(|stays| *stays));
        assert!(same[0].0.keep());
        same.push(enter(&list, "::ffff:192.0.2.2").unwrap());
        assert_eq!(list.len(), PER_SOURCE + 1);
        let gone: Vec<_> = stay(&mut same).await.into_iter().map(|stays| !stays).collect();
        assert_eq!(gone.iter().position(|gone| *gone), Some(1));
        assert_eq!(gone.iter().filter(|gone| **gone).count(), 1);
        assert_eq!(stay(&mut other).await, [true]);
        // Whoever was closed can neither pair nor sign in any more.
        assert!(!same[1].0.keep() && !same[1].0.admitted());
        assert_eq!(list.len(), PER_SOURCE + 1);
        // It gives nothing back a second time.
        drop(same.remove(1));
        assert_eq!(list.len(), PER_SOURCE + 1);
        // One that has signed in stays, and leaves its place to others.
        assert!(same[1].0.admitted());
        assert_eq!(list.len(), PER_SOURCE);
        same.push(enter(&list, "192.0.2.2").unwrap());
        assert!(stay(&mut same).await.iter().all(|stays| *stays));
        drop((same, other));
        assert_eq!(list.len(), 0);
    }

    #[tokio::test]
    async fn at_the_limit_the_most_crowded_source_gives_way() {
        let list = Arrivals::default();
        let mut few = vec![enter(&list, "192.0.2.1").unwrap()];
        // One network of IPv6 is one source.
        let mut crowd: Vec<_> =
            (0..40).map(|n| enter(&list, &format!("2001:db8::{n:x}:1")).unwrap()).collect();
        while list.len() < TOTAL {
            few.push(enter(&list, &format!("198.51.100.{}", few.len())).unwrap());
        }
        for n in 0..10 {
            few.push(enter(&list, &format!("203.0.113.{n}")).unwrap());
            assert_eq!(list.len(), TOTAL);
        }
        assert!(stay(&mut few).await.iter().all(|stays| *stays));
        let stays = stay(&mut crowd).await;
        assert!(stays[..10].iter().all(|stays| !stays) && stays[10..].iter().all(|stays| *stays));
        // Nobody takes the place of a device that pairs.
        for (n, (arrival, _)) in few.iter().chain(&crowd).enumerate() {
            assert_eq!(arrival.keep(), !(few.len()..few.len() + 10).contains(&n));
        }
        assert!(enter(&list, "203.0.113.99").is_none());
        few.pop();
        assert!(enter(&list, "203.0.113.99").is_some());
    }

    #[tokio::test(start_paused = true)]
    async fn an_error_of_the_listener_neither_spins_nor_ends_it() {
        let mut door = Door::default();
        let (mut calls, start) = (0, Instant::now());
        let mut accept = |fails: u32| {
            let mut left = fails;
            calls += fails + 1;
            move || {
                left = left.wrapping_sub(1);
                let failed = left < u32::MAX / 2;
                async move { if failed { Err(io::Error::other("no more files")) } else { Ok(7) } }
            }
        };
        assert_eq!(door.next(accept(20)).await, 7);
        // 50, 100, 200, 400 and 800 ms, and then one second each.
        assert_eq!(start.elapsed().as_millis() / 10, 1655);
        assert_eq!(door.errors.count, 19, "one of them was logged");
        // It starts again with a short pause.
        let again = Instant::now();
        assert_eq!(door.next(accept(1)).await, 7);
        assert_eq!(again.elapsed().as_millis() / 10, 5);
        assert_eq!(calls, 23);
        // A client that went away is no reason to wait.
        let again = Instant::now();
        let mut gone = 3;
        let next = door.next(|| {
            gone -= 1;
            let result = if gone > 0 { Err(io::ErrorKind::ConnectionReset.into()) } else { Ok(8) };
            async move { result }
        });
        assert_eq!(next.await, 8);
        assert_eq!(again.elapsed(), Duration::ZERO);
        tokio::time::advance(REPORT).await;
        assert_eq!(door.errors.add(), Some(21));
        assert_eq!(door.errors.add(), None);
    }
}
