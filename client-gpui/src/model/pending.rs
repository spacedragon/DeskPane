//! Long-term pairings whose result has not arrived. An entry is written before
//! the code is proven to the Host, so that the same attempt can be repeated
//! after a lost connection or a restart. It holds no code, key or token.
use std::{
    fs, io,
    path::PathBuf,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use deskpane_code::Attempt;
use deskpane_protocol::code::Bytes;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};

use super::store::PairingLock;

/// How long the Host keeps the result.
const LIFE: Duration = Duration::from_secs(15 * 60);
/// Another process needs the file only for a moment, unless it hangs.
const LOCK_WAIT: Duration = Duration::from_secs(2);

/// Where an attempt was made. The Host repeats a result only over the kind of
/// connection that made it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Place {
    /// `iroh:` and the routes that were used, with the public key of the Host.
    Quic(String),
    /// The address, and the SHA-256 of the certificate that the Host proved.
    Tls { host: String, port: u16, certificate: String },
}

impl Place {
    /// What names this Host for good.
    pub fn identity(&self) -> Option<String> {
        match self {
            Self::Quic(address) => {
                let ticket = address.strip_prefix(deskpane_iroh::PREFIX)?;
                Some(deskpane_iroh::parse_ticket(ticket).ok()?.id.to_string())
            }
            Self::Tls { certificate, .. } => Some(format!("tls:{certificate}")),
        }
    }

    /// The same for a saved pairing.
    pub fn of(record: &super::store::PairedHostRecord) -> String {
        match record.address.starts_with(deskpane_iroh::PREFIX) {
            true => record.cert_fingerprint.clone(),
            false => format!("tls:{}", super::store::normalize_fingerprint(&record.cert_fingerprint)),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pending {
    pub attempt: Attempt,
    pub place: Place,
    pub at_unix: u64,
    /// A newer pairing with the Host was saved, so this one is not offered.
    pub superseded: bool,
}

#[derive(Serialize, Deserialize)]
struct Saved {
    attempt: Bytes<16>,
    /// The hexadecimal public key of the Host, or the hash of its certificate.
    host: String,
    address: String,
    /// `quic` or `tls`.
    transport: String,
    purpose: String,
    at_unix: u64,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    superseded: bool,
}

/// A long-term pairing with `host` was saved, by this attempt or without a
/// code. It and earlier ones, which come later in the list, are not offered.
/// `known` are those that existed when the pairing was queued. Any other may be
/// newer, also from another process, and stays until the Host answers for it.
/// Some of `known` can be newer than the attempt as well. Once that is gone from
/// the list, nothing tells which, so all stay: an old one too many does no harm,
/// but a hidden new one could be the only way to its token.
pub fn supersede(
    list: &mut [Pending],
    host: &str,
    attempt: Option<&Attempt>,
    known: &[Attempt],
) -> bool {
    let first = match attempt {
        Some(attempt) => list.iter().position(|entry| entry.attempt == *attempt),
        None => Some(0),
    };
    let Some(first) = first else { return false };
    let mut changed = false;
    for entry in list.iter_mut().skip(first) {
        if !entry.superseded && entry.place.identity().as_deref() == Some(host) && known.contains(&entry.attempt) {
            entry.superseded = true;
            changed = true;
        }
    }
    changed
}

/// While an update replaces the app, two processes use the file for a moment.
/// Whoever changes it holds its lock from the read to the write.
pub struct PendingStore {
    path: PathBuf,
    turn: Mutex<()>,
    /// What this process has written or read since its start.
    seen: Mutex<Vec<(String, Attempt)>>,
    /// Pairings that were saved while this file could not be changed. The next
    /// change makes up for them, and until then they count for this process.
    owed: Mutex<Vec<Paired>>,
    /// Runs once, after the next read, and before the write if that is a change.
    #[cfg(test)]
    pub(crate) after_read: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    /// Runs once, when another process has the lock.
    #[cfg(test)]
    on_busy: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

/// What `supersede` needs for one saved pairing.
#[derive(Clone)]
struct Paired {
    host: String,
    attempt: Option<Attempt>,
    known: Vec<Attempt>,
}

impl Paired {
    fn apply(&self, list: &mut Vec<Pending>) -> bool {
        let changed = supersede(list, &self.host, self.attempt.as_ref(), &self.known);
        let before = list.len();
        list.retain(|entry| Some(entry.attempt) != self.attempt);
        changed || list.len() != before
    }
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs()
}

fn alive(at: u64, now: u64) -> bool {
    // A clock that was turned back must not keep an entry for longer.
    at <= now + 60 && now.saturating_sub(at) < LIFE.as_secs()
}

impl Pending {
    pub fn new(attempt: Attempt, place: Place) -> Self {
        Self { attempt, place, at_unix: now(), superseded: false }
    }

    /// Whether the Host may still keep the result.
    pub fn alive(&self, now: SystemTime) -> bool {
        alive(self.at_unix, now.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs())
    }

    fn save(&self) -> Option<Saved> {
        let (transport, host, address) = match &self.place {
            Place::Quic(address) => ("quic", self.place.identity()?, address.clone()),
            Place::Tls { host, port, certificate } => {
                ("tls", certificate.clone(), format!("{host}:{port}"))
            }
        };
        Some(Saved {
            attempt: Bytes(self.attempt),
            host,
            address,
            transport: transport.into(),
            purpose: "long_term".into(),
            at_unix: self.at_unix,
            superseded: self.superseded,
        })
    }

    fn load(saved: Saved) -> Option<Self> {
        let place = match saved.transport.as_str() {
            "quic" => {
                let place = Place::Quic(saved.address);
                (place.identity()? == saved.host).then_some(place)?
            }
            "tls" => {
                // An IPv6 address has more colons, but the port comes last.
                let (host, port) = saved.address.rsplit_once(':')?;
                Place::Tls { host: host.into(), port: port.parse().ok()?, certificate: saved.host }
            }
            _ => return None,
        };
        (saved.purpose == "long_term").then_some(Self {
            attempt: saved.attempt.0,
            place,
            at_unix: saved.at_unix,
            superseded: saved.superseded,
        })
    }
}

impl PendingStore {
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            turn: Mutex::default(),
            seen: Mutex::default(),
            owed: Mutex::default(),
            #[cfg(test)]
            after_read: Mutex::default(),
            #[cfg(test)]
            on_busy: Mutex::default(),
        }
    }

    /// Never call it on the thread of a window.
    fn lock(&self) -> io::Result<PairingLock> {
        let end = Instant::now() + LOCK_WAIT;
        loop {
            match PairingLock::of(&self.path) {
                Err(err) if err.kind() == io::ErrorKind::WouldBlock && Instant::now() < end => {
                    #[cfg(test)]
                    if let Some(hook) = self.on_busy.lock().take() {
                        hook();
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                result => return result,
            }
        }
    }

    /// The attempts at this Host by now, in the file and in memory. The window
    /// asks, so a write that is on its way is not waited for. Its attempt is in
    /// memory, and one of another process that is missed just stays.
    pub fn known(&self, host: &str) -> Vec<Attempt> {
        if let Some(_turn) = self.turn.try_lock()
            && self.path.exists()
            && let Ok(_lock) = PairingLock::of(&self.path)
            && let Ok((list, _)) = self.read()
        {
            self.see(&list);
        }
        let seen = self.seen.lock();
        seen.iter().filter(|(of, _)| of == host).map(|(_, attempt)| *attempt).collect()
    }

    fn see(&self, list: &[Pending]) {
        let mut seen = self.seen.lock();
        for entry in list {
            let Some(host) = entry.place.identity() else { continue };
            let entry = (host, entry.attempt);
            if !seen.contains(&entry) {
                seen.push(entry);
            }
        }
    }

    /// The entries that can still be repeated, newest first.
    pub fn list(&self) -> Vec<Pending> {
        let _turn = self.turn.lock();
        // Whoever only looks leaves no file behind, not even that of the lock.
        if matches!(self.path.try_exists(), Ok(false)) {
            return Vec::new();
        }
        let list = self.change(|_| false).unwrap_or_else(|err| {
            tracing::warn!(kind = ?err.kind(), "could not tidy the pairing attempts");
            self.look()
        });
        self.see(&list);
        list
    }

    /// The same without waiting for anyone, and without changing the file. For
    /// a user who has waited for the lock already.
    pub fn peek(&self) -> Vec<Pending> {
        let _turn = self.turn.try_lock();
        let _lock = self.path.exists().then(|| PairingLock::of(&self.path));
        let list = self.look();
        self.see(&list);
        list
    }

    fn look(&self) -> Vec<Pending> {
        // Before the read: a change that ends in between has written what it
        // then takes from here.
        let owed = self.owed.lock().clone();
        let (mut list, _) = self.read().unwrap_or_else(|err| {
            tracing::warn!(kind = ?err.kind(), "could not read the pairing attempts");
            (Vec::new(), false)
        });
        #[cfg(test)]
        self.has_read();
        for paired in &owed {
            paired.apply(&mut list);
        }
        list
    }

    pub fn add(&self, entry: Pending) -> io::Result<()> {
        self.see(std::slice::from_ref(&entry));
        let _turn = self.turn.lock();
        self.change(|list| {
            list.insert(0, entry);
            true
        })?;
        Ok(())
    }

    /// Deletes only the entry of this attempt.
    pub fn remove(&self, attempt: &Attempt) -> io::Result<()> {
        let _turn = self.turn.lock();
        self.change(|list| {
            let before = list.len();
            list.retain(|entry| entry.attempt != *attempt);
            list.len() != before
        })?;
        Ok(())
    }

    /// See `supersede`. It deletes only the entry of this attempt. Earlier ones
    /// of the same Host could only return an older token, so they are kept.
    pub fn paired(
        &self,
        host: &str,
        attempt: Option<&Attempt>,
        known: &[Attempt],
    ) -> io::Result<()> {
        let paired = Paired { host: host.into(), attempt: attempt.copied(), known: known.into() };
        let _turn = self.turn.lock();
        let result = self.change(|list| paired.apply(list));
        if result.is_err() {
            self.owed.lock().push(paired);
        }
        result.map(drop)
    }

    /// Reads, changes and writes under the lock. `edit` tells whether it has
    /// changed the list. The caller holds `turn`.
    fn change(&self, edit: impl FnOnce(&mut Vec<Pending>) -> bool) -> io::Result<Vec<Pending>> {
        let _lock = self.lock()?;
        let (mut list, mut changed) = self.read()?;
        // Not locked during the write, or `peek` would wait for the disk. Only
        // whoever holds `turn` adds to it.
        let owed = self.owed.lock().clone();
        for paired in &owed {
            changed |= paired.apply(&mut list);
        }
        changed |= edit(&mut list);
        #[cfg(test)]
        self.has_read();
        if changed {
            self.write(&list)?;
        }
        self.owed.lock().clear();
        Ok(list)
    }

    #[cfg(test)]
    fn has_read(&self) {
        let hook = self.after_read.lock().take();
        if let Some(hook) = hook {
            hook();
        }
    }

    /// An unreadable file is an error, or the next entry would replace others.
    fn read(&self) -> io::Result<(Vec<Pending>, bool)> {
        let bytes = match fs::read(&self.path) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok((Vec::new(), false)),
            result => result?,
        };
        let now = now();
        let saved: Vec<serde_json::Value> = match serde_json::from_slice(&bytes) {
            Ok(saved) => saved,
            // By now every entry in it is too old, so it blocks nothing for good.
            Err(_) if self.untouched_for(LIFE) => return Ok((Vec::new(), true)),
            Err(err) => return Err(err.into()),
        };
        let count = saved.len();
        let list: Vec<_> = saved
            .into_iter()
            // `Bytes` borrows its text, which a parsed value cannot lend.
            .filter_map(|value| serde_json::from_str(&value.to_string()).ok())
            .filter_map(Pending::load)
            .filter(|entry| alive(entry.at_unix, now))
            .collect();
        let stale = list.len() != count;
        Ok((list, stale))
    }

    fn untouched_for(&self, time: Duration) -> bool {
        let modified = fs::metadata(&self.path).and_then(|data| data.modified());
        modified.is_ok_and(|at| at.elapsed().is_ok_and(|age| age >= time))
    }

    /// The caller holds the lock since it has read the list.
    fn write(&self, list: &[Pending]) -> io::Result<()> {
        if list.is_empty() {
            return match fs::remove_file(&self.path) {
                Err(err) if err.kind() != io::ErrorKind::NotFound => Err(err),
                _ => Ok(()),
            };
        }
        let saved: Vec<_> = list.iter().filter_map(Pending::save).collect();
        let parent = self.path.parent().ok_or(io::ErrorKind::InvalidInput)?;
        fs::create_dir_all(parent)?;
        let mut file = tempfile::NamedTempFile::new_in(parent)?;
        serde_json::to_writer_pretty(&mut file, &saved)?;
        file.as_file().sync_all()?;
        file.persist(&self.path).map_err(|e| e.error)?;
        Ok(())
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use deskpane_iroh::{EndpointAddr, EndpointTicket, SecretKey};

    fn entry(byte: u8, age: u64) -> Pending {
        let addr = EndpointAddr::new(SecretKey::generate().public())
            .with_ip_addr("192.0.2.20:39450".parse().unwrap());
        let mut entry = Pending::new([byte; 16], Place::Quic(format!("iroh:{}", EndpointTicket::new(addr))));
        entry.at_unix -= age;
        entry
    }

    #[test]
    fn keeps_the_newest_first_and_removes_only_its_own() {
        let dir = tempfile::tempdir().unwrap();
        let store = PendingStore::new(dir.path().join("client_pending.json"));
        assert!(store.list().is_empty() && store.known("host").is_empty());
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
        store.remove(&[9; 16]).unwrap();
        assert!(!store.path.exists());
        let (first, second) = (entry(1, 5), entry(2, 0));
        store.add(first.clone()).unwrap();
        store.add(second.clone()).unwrap();
        let reopened = PendingStore::new(store.path.clone());
        assert_eq!(reopened.list(), [second.clone(), first.clone()]);
        reopened.remove(&second.attempt).unwrap();
        assert_eq!(store.list(), [first.clone()]);
        store.remove(&first.attempt).unwrap();
        assert!(!store.path.exists());
    }

    /// Lets another process begin this attempt while `store` is between its next
    /// read and write. The thread ends when the attempt is on the disk.
    pub(crate) fn meanwhile(store: &PendingStore, entry: Pending) -> std::thread::JoinHandle<()> {
        let other = PendingStore::new(store.path.clone());
        let (go, wait) = std::sync::mpsc::channel::<()>();
        let (tell, state) = std::sync::mpsc::channel();
        let busy = tell.clone();
        *other.on_busy.lock() = Some(Box::new(move || busy.send("waits").unwrap()));
        let thread = std::thread::spawn(move || {
            wait.recv().unwrap();
            other.add(entry).unwrap();
            let _ = tell.send("has written");
        });
        *store.after_read.lock() = Some(Box::new(move || {
            go.send(()).unwrap();
            // Without a lock it would write now, and lose that right after.
            assert_eq!(state.recv_timeout(Duration::from_secs(20)), Ok("waits"));
        }));
        thread
    }

    #[test]
    fn no_change_undoes_what_another_process_adds_meanwhile() {
        type Change = fn(&PendingStore, &Pending);
        let changes: [(&str, Change, &[u8]); 4] = [
            ("add", |store, host| store.add(Pending { attempt: [4; 16], ..host.clone() }).unwrap(), &[9, 4, 2, 1]),
            ("remove", |store, _| store.remove(&[1; 16]).unwrap(), &[9, 2]),
            ("paired", |store, host| {
                let id = host.place.identity().unwrap();
                store.paired(&id, Some(&[2; 16]), &store.known(&id)).unwrap();
            }, &[9, 1]),
            ("list", |store, _| assert_eq!(store.list().len(), 2), &[9, 2, 1]),
        ];
        for (name, change, expected) in changes {
            let dir = tempfile::tempdir().unwrap();
            let store = PendingStore::new(dir.path().join("client_pending.json"));
            let host = entry(1, 0);
            // The expired one lets a mere `list` write as well.
            let newer = Pending { attempt: [2; 16], ..host.clone() };
            store.write(&[newer, host.clone(), entry(7, 15 * 60)]).unwrap();

            let other = meanwhile(&store, Pending { attempt: [9; 16], ..host.clone() });
            change(&store, &host);
            other.join().unwrap();
            let left = PendingStore::new(store.path.clone()).list();
            assert_eq!(left.iter().map(|e| e.attempt[0]).collect::<Vec<_>>(), expected, "{name}");
            assert!(!left[0].superseded, "{name}");
        }
    }

    #[test]
    fn a_process_that_hangs_with_the_lock_stops_only_changes() {
        let dir = tempfile::tempdir().unwrap();
        let store = PendingStore::new(dir.path().join("client_pending.json"));
        let host = entry(1, 0);
        let id = host.place.identity().unwrap();
        store.add(host.clone()).unwrap();
        let before = fs::read(&store.path).unwrap();
        let hangs = PairingLock::of(&store.path).unwrap();
        // The window does not wait at all, and still knows its own attempts.
        let start = Instant::now();
        assert_eq!(store.known(&id), [[1; 16]]);
        assert!(start.elapsed() < LOCK_WAIT);
        assert_eq!(store.list(), [host]);
        let blocked = store.add(entry(2, 0)).unwrap_err();
        assert_eq!(blocked.kind(), io::ErrorKind::WouldBlock);
        assert!(start.elapsed() >= 2 * LOCK_WAIT);
        assert_eq!(fs::read(&store.path).unwrap(), before);
        // The user hears of that at once, and not after the same wait again.
        let start = Instant::now();
        assert_eq!(store.peek().len(), 1);
        assert!(start.elapsed() < LOCK_WAIT);
        drop(hangs);
        store.add(entry(2, 0)).unwrap();
        assert_eq!(store.list().len(), 2);
    }

    #[test]
    fn a_cleanup_that_was_kept_out_is_made_up_for_by_the_next_change() {
        type Change = fn(&PendingStore);
        let changes: [(&str, Change); 3] = [
            ("list", |store| assert_eq!(store.list().len(), 3)),
            ("add", |store| store.add(entry(8, 0)).unwrap()),
            ("remove", |store| store.remove(&[7; 16]).unwrap()),
        ];
        for (name, change) in changes {
            let dir = tempfile::tempdir().unwrap();
            let store = PendingStore::new(dir.path().join("client_pending.json"));
            let host = entry(1, 0);
            let id = host.place.identity().unwrap();
            let at = |byte: u8| Pending { attempt: [byte; 16], ..host.clone() };
            store.write(&[at(2), entry(5, 0), host.clone()]).unwrap();
            let known = store.known(&id);
            let hangs = PairingLock::of(&store.path).unwrap();
            assert!(store.paired(&id, Some(&[2; 16]), &known).is_err());
            // This process does not offer them even now.
            let state = |list: Vec<Pending>| -> Vec<_> {
                list.iter().filter(|e| e.attempt[0] < 8).map(|e| (e.attempt[0], e.superseded)).collect()
            };
            assert_eq!(state(store.peek()), [(5, false), (1, true)], "{name}");
            drop(hangs);
            // One that begins after the pairing is not one of its attempts.
            let other = PendingStore::new(store.path.clone());
            other.add(at(3)).unwrap();
            change(&store);
            assert!(store.owed.lock().is_empty(), "{name}");
            let left = state(PendingStore::new(store.path.clone()).peek());
            assert_eq!(left, [(3, false), (5, false), (1, true)], "{name}");
        }
    }

    /// The answer to attempt 2 comes when another process has begun attempt 3.
    /// Then 2 is deleted or expires before the cleanup finds it.
    #[test]
    fn a_cleanup_without_its_attempt_hides_no_newer_one() {
        for (expired, kept_out) in [(false, false), (false, true), (true, false), (true, true)] {
            let dir = tempfile::tempdir().unwrap();
            let store = PendingStore::new(dir.path().join("client_pending.json"));
            let host = entry(1, 0);
            let id = host.place.identity().unwrap();
            let at = |byte: u8| Pending { attempt: [byte; 16], ..host.clone() };
            store.write(&[at(3), at(2), at(1)]).unwrap();
            let known = store.known(&id);
            assert!(known.contains(&[3; 16]));
            let state = |list: Vec<Pending>| -> Vec<_> {
                list.iter().map(|e| (e.attempt[0], e.superseded)).collect()
            };
            if kept_out {
                let _hangs = PairingLock::of(&store.path).unwrap();
                assert!(store.paired(&id, Some(&[2; 16]), &known).is_err());
                assert_eq!(state(store.peek()), [(3, false), (1, true)]);
            }
            let other = PendingStore::new(store.path.clone());
            if expired {
                let old = |byte| Pending { at_unix: host.at_unix - LIFE.as_secs(), ..at(byte) };
                other.write(&[at(3), old(2), old(1)]).unwrap();
            } else {
                other.remove(&[2; 16]).unwrap();
            }
            if !kept_out {
                store.paired(&id, Some(&[2; 16]), &known).unwrap();
            }
            let expected = if expired { &[(3, false)][..] } else { &[(3, false), (1, false)] };
            let case = format!("expired: {expired}, kept out: {kept_out}");
            assert_eq!(state(store.peek()), expected, "{case}");
            assert_eq!(state(store.list()), expected, "{case}");
            assert!(store.owed.lock().is_empty(), "{case}");
            // Also after a restart its result can be fetched.
            assert_eq!(state(PendingStore::new(store.path.clone()).list()), expected, "{case}");
        }
    }

    /// A look neither waits for a change that is about to write, nor mixes the
    /// file from before with what is owed after it.
    #[test]
    fn a_look_during_a_late_cleanup_offers_nothing_old() {
        let dir = tempfile::tempdir().unwrap();
        let store = std::sync::Arc::new(PendingStore::new(dir.path().join("client_pending.json")));
        let host = entry(1, 0);
        let id = host.place.identity().unwrap();
        let at = |byte: u8| Pending { attempt: [byte; 16], ..host.clone() };
        store.write(&[at(2), at(1)]).unwrap();
        let known = store.known(&id);
        let hangs = PairingLock::of(&store.path).unwrap();
        assert!(store.paired(&id, Some(&[2; 16]), &known).is_err());
        drop(hangs);
        PendingStore::new(store.path.clone()).add(at(3)).unwrap();

        let limit = Duration::from_secs(20);
        let (tell, state) = std::sync::mpsc::channel();
        let (go, wait) = std::sync::mpsc::channel::<()>();
        let has_read = tell.clone();
        *store.after_read.lock() = Some(Box::new(move || {
            has_read.send("has read").unwrap();
            wait.recv_timeout(limit).expect("the look waits for the change");
        }));
        let writer = std::thread::spawn({
            let store = store.clone();
            move || {
                store.list();
                tell.send("has written").unwrap();
            }
        });
        assert_eq!(state.recv_timeout(limit), Ok("has read"));
        let look = || store.peek().iter().map(|e| (e.attempt[0], e.superseded)).collect::<Vec<_>>();
        let expected = [(3, false), (1, true)];
        assert_eq!(look(), expected, "before the write");
        *store.after_read.lock() = Some(Box::new(move || {
            go.send(()).unwrap();
            assert_eq!(state.recv_timeout(limit), Ok("has written"));
        }));
        assert_eq!(look(), expected, "around the write");
        writer.join().unwrap();
        assert!(store.owed.lock().is_empty());
        assert_eq!(look(), expected, "after the write");
    }

    #[test]
    fn a_saved_pairing_hides_only_earlier_entries_of_its_host() {
        let dir = tempfile::tempdir().unwrap();
        let store = PendingStore::new(dir.path().join("client_pending.json"));
        let other = entry(9, 0);
        let host = entry(1, 0);
        let at = |byte: u8| Pending { attempt: [byte; 16], ..host.clone() };
        for entry in [at(1), other.clone(), at(2), at(3)] {
            store.add(entry).unwrap();
        }
        let state = || -> Vec<_> {
            PendingStore::new(store.path.clone()).list().iter().map(|e| (e.attempt[0], e.superseded)).collect()
        };
        let id = &host.place.identity().unwrap()[..];
        store.paired(id, Some(&[2; 16]), &store.known(id)).unwrap();
        assert_eq!(state(), [(3, false), (9, false), (1, true)]);
        // Paired again without a code.
        store.paired(id, None, &store.known(id)).unwrap();
        assert_eq!(state(), [(3, true), (9, false), (1, true)]);
        store.paired(&entry(4, 0).place.identity().unwrap(), Some(&[4; 16]), &store.known(id)).unwrap();
        assert_eq!(state().len(), 3);
        // The approval was slow to save, and the user began another attempt.
        let known = store.known(id);
        store.add(at(5)).unwrap();
        store.paired(id, None, &known).unwrap();
        assert_eq!(state(), [(5, false), (3, true), (9, false), (1, true)]);
        // What another process has added by now is known without a `list`.
        PendingStore::new(store.path.clone()).add(at(6)).unwrap();
        let mut known = store.known(id);
        known.sort();
        assert_eq!(known, [[1; 16], [2; 16], [3; 16], [5; 16], [6; 16]]);
    }

    #[test]
    fn drops_entries_after_fifteen_minutes_and_unknown_ones() {
        let dir = tempfile::tempdir().unwrap();
        let store = PendingStore::new(dir.path().join("client_pending.json"));
        store.add(entry(1, 15 * 60)).unwrap();
        store.add(entry(2, 15 * 60 - 5)).unwrap();
        let mut future = entry(3, 0);
        future.at_unix += 3600;
        store.add(future).unwrap();
        let left = store.list();
        assert_eq!(left.iter().map(|e| e.attempt[0]).collect::<Vec<_>>(), [2]);
        let text = fs::read_to_string(&store.path).unwrap();
        assert_eq!(text.matches("attempt").count(), 1);
        // A later version may add another kind of connection.
        fs::write(&store.path, text.replace("quic", "other")).unwrap();
        assert!(store.list().is_empty());
    }

    #[test]
    fn an_attempt_over_tls_keeps_its_address_and_certificate() {
        let dir = tempfile::tempdir().unwrap();
        let store = PendingStore::new(dir.path().join("client_pending.json"));
        let at = |byte: u8, host: &str, certificate: &str| {
            let (host, certificate) = (host.into(), certificate.repeat(32));
            Pending::new([byte; 16], Place::Tls { host, port: 39450, certificate })
        };
        let (old, other, new) = (at(1, "fe80::1", "ab"), at(2, "desk.lan", "cd"), at(3, "192.0.2.1", "ab"));
        for entry in [&old, &other, &new] {
            store.add(entry.clone()).unwrap();
        }
        assert_eq!(PendingStore::new(store.path.clone()).list(), [new.clone(), other.clone(), old]);
        // The certificate names the Host, not the address.
        let host = new.place.identity().unwrap();
        store.paired(&host, Some(&new.attempt), &store.known(&host)).unwrap();
        let left: Vec<_> = store.list().iter().map(|e| (e.attempt[0], e.superseded)).collect();
        assert_eq!(left, [(2, false), (1, true)]);
    }

    #[test]
    fn an_unreadable_file_is_never_replaced_while_it_may_matter() {
        let dir = tempfile::tempdir().unwrap();
        let store = PendingStore::new(dir.path().join("client_pending.json"));
        store.add(entry(1, 0)).unwrap();
        // Cut off in the middle, with the entry still in it.
        let mut broken = fs::read(&store.path).unwrap();
        broken.pop();
        fs::write(&store.path, &broken).unwrap();
        assert!(store.list().is_empty());
        assert!(store.add(entry(2, 0)).is_err());
        assert!(store.remove(&[1; 16]).is_err());
        assert_eq!(fs::read(&store.path).unwrap(), broken);
        // Nothing in it can be repeated any more.
        let file = fs::File::options().write(true).open(&store.path).unwrap();
        file.set_modified(SystemTime::now() - LIFE).unwrap();
        drop(file);
        store.add(entry(2, 0)).unwrap();
        assert_eq!(store.list().len(), 1);

        // A path that cannot be read as a file.
        let store = PendingStore::new(dir.path().join("folder"));
        fs::create_dir(&store.path).unwrap();
        fs::write(store.path.join("kept"), "A").unwrap();
        assert!(store.add(entry(2, 0)).is_err());
        assert!(store.list().is_empty());
        assert_eq!(fs::read(store.path.join("kept")).unwrap(), b"A");
    }
}
