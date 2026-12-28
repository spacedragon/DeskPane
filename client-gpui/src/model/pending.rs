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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pending {
    pub attempt: Attempt,
    /// `iroh:` and the routes that were used, with the public key of the Host.
    pub address: String,
    pub at_unix: u64,
}

#[derive(Serialize, Deserialize)]
struct Saved {
    attempt: Bytes<16>,
    /// The hexadecimal public key of the Host.
    host: String,
    address: String,
    /// A result can only be repeated over the kind of connection that made it.
    transport: String,
    purpose: String,
    at_unix: u64,
}

pub struct PendingStore {
    path: PathBuf,
    turn: Mutex<()>,
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs()
}

fn alive(at: u64, now: u64) -> bool {
    // A clock that was turned back must not keep an entry for longer.
    at <= now + 60 && now.saturating_sub(at) < LIFE.as_secs()
}

impl Pending {
    pub fn new(attempt: Attempt, address: String) -> Self {
        Self { attempt, address, at_unix: now() }
    }

    pub fn host(&self) -> Option<deskpane_iroh::EndpointId> {
        let ticket = self.address.strip_prefix(deskpane_iroh::PREFIX)?;
        Some(deskpane_iroh::parse_ticket(ticket).ok()?.id)
    }

    fn save(&self) -> Option<Saved> {
        Some(Saved {
            attempt: Bytes(self.attempt),
            host: self.host()?.to_string(),
            address: self.address.clone(),
            transport: "quic".into(),
            purpose: "long_term".into(),
            at_unix: self.at_unix,
        })
    }

    fn load(saved: Saved) -> Option<Self> {
        let entry = Self {
            attempt: saved.attempt.0,
            address: saved.address,
            at_unix: saved.at_unix,
        };
        (saved.transport == "quic"
            && saved.purpose == "long_term"
            && entry.host()?.to_string() == saved.host)
            .then_some(entry)
    }
}

impl PendingStore {
    pub fn new(path: PathBuf) -> Self {
        Self { path, turn: Mutex::default() }
    }

    /// The entries that can still be repeated, newest first.
    pub fn list(&self) -> Vec<Pending> {
        let _turn = self.turn.lock();
        let (list, stale) = self.read();
        if stale && let Err(err) = self.write(&list) {
            tracing::warn!(kind = ?err.kind(), "could not drop expired pairing attempts");
        }
        list
    }

    pub fn add(&self, entry: Pending) -> io::Result<()> {
        let _turn = self.turn.lock();
        let (mut list, _) = self.read();
        list.insert(0, entry);
        self.write(&list)
    }

    /// Deletes only the entry of this attempt.
    pub fn remove(&self, attempt: &Attempt) -> io::Result<()> {
        let _turn = self.turn.lock();
        let (mut list, stale) = self.read();
        let before = list.len();
        list.retain(|entry| entry.attempt != *attempt);
        if stale || list.len() != before {
            self.write(&list)?;
        }
        Ok(())
    }

    fn read(&self) -> (Vec<Pending>, bool) {
        let Ok(bytes) = fs::read(&self.path) else {
            return (Vec::new(), false);
        };
        let now = now();
        let saved: Vec<serde_json::Value> = serde_json::from_slice(&bytes).unwrap_or_default();
        let count = saved.len();
        let list: Vec<_> = saved
            .into_iter()
            // `Bytes` borrows its text, which a parsed value cannot lend.
            .filter_map(|value| serde_json::from_str(&value.to_string()).ok())
            .filter_map(Pending::load)
            .filter(|entry| alive(entry.at_unix, now))
            .collect();
        let stale = list.len() != count;
        (list, stale)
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
        let mut entry = Pending::new([byte; 16], format!("iroh:{}", EndpointTicket::new(addr)));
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
        fs::write(&store.path, text.replace("quic", "tls")).unwrap();
        assert!(store.list().is_empty());
        fs::write(&store.path, "broken").unwrap();
        assert!(store.list().is_empty());
    }
}
