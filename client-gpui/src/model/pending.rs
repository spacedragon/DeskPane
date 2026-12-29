//! Long-term pairings whose result has not arrived. An entry is written before
//! the code is proven to the Host, so that the same attempt can be repeated
//! after a lost connection or a restart. It holds no code, key or token.
use std::{
    fs, io,
    path::PathBuf,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use deskpane_code::Attempt;
use deskpane_protocol::code::Bytes;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};

/// How long the Host keeps the result.
const LIFE: Duration = Duration::from_secs(15 * 60);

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
pub fn supersede(
    list: &mut [Pending],
    host: &str,
    attempt: Option<&Attempt>,
    known: &[Attempt],
) -> bool {
    let own = list.iter().position(|entry| Some(&entry.attempt) == attempt);
    let mut changed = false;
    for entry in list.iter_mut().skip(own.unwrap_or(0)) {
        if !entry.superseded && entry.place.identity().as_deref() == Some(host) && known.contains(&entry.attempt) {
            entry.superseded = true;
            changed = true;
        }
    }
    changed
}

pub struct PendingStore {
    path: PathBuf,
    turn: Mutex<()>,
    /// What this process has written or read since its start.
    seen: Mutex<Vec<(String, Attempt)>>,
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
        Self { path, turn: Mutex::default(), seen: Mutex::default() }
    }

    /// The attempts at this Host by now, in the file and in memory. The window
    /// asks, so a write that is on its way is not waited for. Its attempt is in
    /// memory, and one of another process that is missed just stays.
    pub fn known(&self, host: &str) -> Vec<Attempt> {
        if let Some(_turn) = self.turn.try_lock()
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
        let (list, stale) = self.read().unwrap_or_else(|err| {
            tracing::warn!(kind = ?err.kind(), "could not read the pairing attempts");
            (Vec::new(), false)
        });
        if stale && let Err(err) = self.write(&list) {
            tracing::warn!(kind = ?err.kind(), "could not drop expired pairing attempts");
        }
        self.see(&list);
        list
    }

    pub fn add(&self, entry: Pending) -> io::Result<()> {
        self.see(std::slice::from_ref(&entry));
        let _turn = self.turn.lock();
        let (mut list, _) = self.read()?;
        list.insert(0, entry);
        self.write(&list)
    }

    /// Deletes only the entry of this attempt.
    pub fn remove(&self, attempt: &Attempt) -> io::Result<()> {
        let _turn = self.turn.lock();
        let (mut list, stale) = self.read()?;
        let before = list.len();
        list.retain(|entry| entry.attempt != *attempt);
        if stale || list.len() != before {
            self.write(&list)?;
        }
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
        let _turn = self.turn.lock();
        let (mut list, mut changed) = self.read()?;
        changed |= supersede(&mut list, host, attempt, known);
        let before = list.len();
        list.retain(|entry| Some(&entry.attempt) != attempt);
        if changed || list.len() != before { self.write(&list) } else { Ok(()) }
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
mod tests {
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
        assert!(store.list().is_empty());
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
