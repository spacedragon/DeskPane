use deskpane_i18n as tr;
use parking_lot::Mutex;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::pairings::Change;
use crate::model::state::{TransportKind, VideoSourcePreference};
use crate::sync::SyncModePolicy;

/// Marks the record of a temporary visit. Nothing with this mark is written
/// to disk, and it never replaces a pairing with the same Host.
pub const VISIT: &str = "visit:";

pub fn is_visit(host_id: &str) -> bool {
    host_id.starts_with(VISIT)
}

/// 100% schema-compatible with Swift `DeskPaneCore.PairedHostRecord` in `~/.deskpane/client_hosts.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PairedHostRecord {
    pub host_id: String,
    pub host_name: String,
    /// Legacy host/IP or iroh:<EndpointTicket>. A ticket uses port 0 and pins
    /// the hex EndpointId in certFingerprint, preserving the Swift JSON schema.
    pub address: String,
    pub port: u16,
    pub cert_fingerprint: String,
    pub auth_token: String,
    #[serde(default)]
    pub clipboard_enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selected_display_id: Option<String>,
    /// The name of this device at a Host that was paired with a code over TLS.
    /// The Host derived it from the device key. Others use `clientId` below.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_id: Option<String>,
    /// Physical network interfaces of the Host, recorded at pairing and
    /// refreshed on every connection, for wake-on-LAN. Absent for devices
    /// paired before this was recorded.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub wake_interfaces: Vec<deskpane_protocol::PhysicalInterface>,
    /// Whether the Host negotiated remote power control, as last reported
    /// on a connection. `None` means never reported (for example, a
    /// pairing made before this was recorded).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub power_capable: Option<bool>,
}

impl PairedHostRecord {
    /// Legacy TLS records inherit the installation identity. Freeze it at
    /// dial time, so a late response cannot be attributed to a new client.
    pub(crate) fn effective_pairing<'a>(&'a self, own: &str) -> std::borrow::Cow<'a, Self> {
        if self.client_id.is_none() && !self.host_id.starts_with(deskpane_iroh::PREFIX) && !is_visit(&self.host_id) {
            std::borrow::Cow::Owned(Self { client_id: Some(own.to_owned()), ..self.clone() })
        } else {
            std::borrow::Cow::Borrowed(self)
        }
    }

    /// A route or friendly name can change without replacing the pairing.
    pub(crate) fn same_pairing(&self, other: &Self) -> bool {
        self.host_id == other.host_id && self.cert_fingerprint == other.cert_fingerprint
            && self.auth_token == other.auth_token && self.client_id == other.client_id
    }

    /// The name to use over TLS, where `own` is the one of this installation.
    pub fn client_id(&self, own: String) -> String {
        self.client_id.clone().unwrap_or(own)
    }

    /// One entry of the list in the file.
    pub(super) fn read(value: &serde_json::Value) -> std::io::Result<Self> {
        let mut host = Self::deserialize(value)?;
        host.cert_fingerprint = normalize_fingerprint(&host.cert_fingerprint);
        Ok(host)
    }

    pub fn route_label(&self) -> String {
        if let Some(ticket) = self.address.strip_prefix(deskpane_iroh::PREFIX) {
            let short_id: String = self.cert_fingerprint.chars().take(12).collect();
            if let Ok(addr) = deskpane_iroh::parse_ticket(ticket) {
                let preferred_ip = addr
                    .ip_addrs()
                    .find(|sa| sa.is_ipv4() && !sa.ip().is_loopback())
                    .or_else(|| addr.ip_addrs().find(|sa| !sa.ip().is_loopback()))
                    .or_else(|| addr.ip_addrs().next());
                if let Some(sa) = preferred_ip {
                    return if short_id.is_empty() {
                        sa.ip().to_string()
                    } else {
                        format!("{} · {short_id}", sa.ip())
                    };
                }
                if addr.relay_urls().next().is_some() {
                    return if short_id.is_empty() {
                        tr::auto_relay().to_string()
                    } else {
                        tr::auto_relay_id(&short_id)
                    };
                }
            }
            return if short_id.is_empty() {
                tr::discovered_node().to_string()
            } else {
                tr::lan_node(&short_id)
            };
        }
        format!("{}:{}", self.address, self.port)
    }

    pub fn connection_path_label(&self) -> &'static str {
        if let Some(ticket) = self.address.strip_prefix(deskpane_iroh::PREFIX) {
            if let Ok(addr) = deskpane_iroh::parse_ticket(ticket) {
                // A saved relay is a fallback, not evidence that the current path uses it.
                if addr.relay_urls().next().is_some() {
                    return tr::auto_route();
                }
                if addr.ip_addrs().next().is_some() {
                    return tr::route_direct();
                }
            }
            return tr::route_direct();
        }
        TransportKind::infer_from_address(&self.address).label()
    }
}

/// 100% schema-compatible with Swift `DeskPaneCore.ClientStoreData` in `~/.deskpane/client_hosts.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClientStoreData {
    pub client_id: String,
    pub client_name: String,
    #[serde(default)]
    pub hosts: Vec<PairedHostRecord>,
}

impl Default for ClientStoreData {
    fn default() -> Self {
        Self {
            client_id: Uuid::new_v4().to_string().to_uppercase(),
            client_name: crate::platform::machine_name(),
            hosts: Vec::new(),
        }
    }
}

/// The same Host with the same authorization. Pairing again replaces it.
#[derive(Clone, PartialEq, Eq)]
pub struct Grant {
    host_id: String,
    fingerprint: String,
    token: String,
}

impl Grant {
    pub(super) fn of(host: &PairedHostRecord) -> Self {
        Self {
            host_id: host.host_id.clone(),
            fingerprint: normalize_fingerprint(&host.cert_fingerprint),
            token: host.auth_token.clone(),
        }
    }
}

pub struct PairingStore {
    file_path: PathBuf,
    /// Devices whose clipboard was turned off while saving failed. The file
    /// still says on until some later save, so no reload may believe it.
    /// Only a pairing that the user saw is changed in the file.
    unsaved_off: Mutex<HashMap<String, Vec<Grant>>>,
    #[cfg(test)]
    before_replace: Option<Box<dyn Fn() + Send + Sync>>,
}

/// What a write has done. A result tells whether a change made a difference.
pub(crate) struct Saved {
    pub(crate) data: ClientStoreData,
    pub(crate) results: Vec<std::io::Result<bool>>,
}

// Never unlink this sidecar. Replacing the JSON changes its inode and would
// allow a second process to lock a different file during the same transaction.
pub(crate) struct PairingLock(fs::File);

impl PairingLock {
    /// Locks this file against other processes, in a second file beside it.
    pub(super) fn of(path: &Path) -> std::io::Result<Self> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut options = fs::File::options();
        options.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let file = options.open(path.with_added_extension("lock"))?;
        // Report contention, as another writer may stall for good.
        file.try_lock()?;
        Ok(Self(file))
    }
}

impl Drop for PairingLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

/// New routes to a paired Host are saved at any time, and the user never sees
/// them. They are no reason to refuse a change.
fn same_list(shown: &ClientStoreData, saved: &ClientStoreData) -> bool {
    let mut saved = saved.clone();
    for host in &mut saved.hosts {
        let pairing = Grant::of(host);
        if let Some(shown) = shown.hosts.iter().find(|shown| Grant::of(shown) == pairing) {
            host.address.clone_from(&shown.address);
        }
    }
    shown == &saved
}

impl PairingStore {
    pub fn new(file_path: PathBuf) -> Self {
        Self {
            file_path,
            unsaved_off: Mutex::default(),
            #[cfg(test)]
            before_replace: None,
        }
    }

    pub fn default_path() -> PathBuf {
        crate::platform::profile_dir().join("client_hosts.json")
    }

    pub fn open_default() -> Self {
        Self::new(Self::default_path())
    }

    pub fn path(&self) -> &Path {
        &self.file_path
    }

    pub(crate) fn lock(&self) -> std::io::Result<PairingLock> {
        PairingLock::of(&self.file_path)
    }

    fn parse(&self, bytes: &[u8]) -> std::io::Result<ClientStoreData> {
        let mut data: ClientStoreData = serde_json::from_slice(bytes)?;
        for host in &mut data.hosts {
            host.cert_fingerprint = normalize_fingerprint(&host.cert_fingerprint);
        }
        self.keep_off(&mut data);
        Ok(data)
    }

    pub(super) fn keep_off(&self, data: &mut ClientStoreData) {
        let unsaved_off = self.unsaved_off.lock();
        for host in &mut data.hosts {
            host.clipboard_enabled &= !unsaved_off.contains_key(&host.host_id);
        }
    }

    pub fn load(&self) -> ClientStoreData {
        self.load_or_create().unwrap_or_default()
    }

    /// What is saved now. Unlike `load`, never creates a file or hides an error.
    pub(crate) fn reload(&self) -> std::io::Result<ClientStoreData> {
        self.parse(&fs::read(&self.file_path)?)
    }

    fn load_or_create(&self) -> std::io::Result<ClientStoreData> {
        match self.reload() {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            read => return read,
        }
        let _lock = self.lock()?;
        match self.reload() {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                let fresh = ClientStoreData::default();
                self.write_json(&serde_json::to_vec_pretty(&fresh)?, None)?;
                Ok(fresh)
            }
            read => read,
        }
    }

    fn write_json(&self, json: &[u8], original: Option<&[u8]>) -> std::io::Result<()> {
        use std::io::Write;
        let parent = self.file_path.parent().unwrap_or(Path::new("."));
        let mut file = tempfile::NamedTempFile::new_in(parent)?;
        file.write_all(json)?;
        file.as_file().sync_all()?;
        if let Some(bytes) = original
            && fs::read(&self.file_path)? != bytes
        {
            return Err(std::io::Error::other("Pairings changed during save"));
        }
        #[cfg(test)]
        if let Some(hook) = &self.before_replace {
            hook();
        }
        file.persist(&self.file_path).map_err(|e| e.error)?;
        Ok(())
    }

    /// Saves the whole record, with its settings.
    pub fn upsert_host(
        &self,
        record: PairedHostRecord,
        current: &ClientStoreData,
    ) -> std::io::Result<ClientStoreData> {
        let known = current.hosts.iter().find(|host| host.host_id == record.host_id);
        let expected = vec![known.map(Grant::of)];
        let (attempt, known, request) = (None, Vec::new(), 0);
        let pair = Change::Pair { record, expected, attempt, known, request, settings: true };
        self.save_one(Some(current), pair)
    }

    pub fn remove_host(
        &self,
        host_id: &str,
        current: &ClientStoreData,
    ) -> std::io::Result<ClientStoreData> {
        let host = current.hosts.iter().find(|host| host.host_id == host_id);
        let host = host.ok_or(std::io::ErrorKind::NotFound)?.clone();
        self.save_one(Some(current), Change::Unpair(host))
    }

    #[cfg(test)]
    pub(crate) fn rename_host(
        &self,
        host_id: &str,
        name: &str,
        current: &ClientStoreData,
    ) -> std::io::Result<ClientStoreData> {
        let host = current.hosts.iter().find(|host| host.host_id == host_id);
        let host = host.ok_or(std::io::ErrorKind::NotFound)?.clone();
        self.save_one(Some(current), Change::Name { host, name: name.into() })
    }

    #[cfg(test)]
    pub(crate) fn set_display(
        &self,
        host: &PairedHostRecord,
        display_id: &str,
    ) -> std::io::Result<ClientStoreData> {
        let (host_id, grants) = (host.host_id.clone(), vec![Grant::of(host)]);
        self.save_one(None, Change::Display { host_id, grants, display_id: display_id.into() })
    }

    #[cfg(test)]
    pub(crate) fn set_clipboard(
        &self,
        host: &PairedHostRecord,
        enabled: bool,
    ) -> std::io::Result<ClientStoreData> {
        let (host_id, grants) = (host.host_id.clone(), vec![Grant::of(host)]);
        self.save_one(None, Change::Clipboard { host_id, grants, enabled })
    }

    fn save_one(
        &self,
        shown: Option<&ClientStoreData>,
        change: Change,
    ) -> std::io::Result<ClientStoreData> {
        let Saved { data, mut results } = self.save(shown, &[change])?;
        results.remove(0).map(|_| data)
    }

    /// Whether the file may still say on for a device that was turned off.
    pub(crate) fn has_unsaved_off(&self, host_id: &str) -> bool {
        self.unsaved_off.lock().contains_key(host_id)
    }

    pub(super) fn has_any_unsaved_off(&self) -> bool {
        !self.unsaved_off.lock().is_empty()
    }

    /// Applies the changes to what the file says now, in one write. `shown` is
    /// the list that the user saw. An error means that nothing was written.
    ///
    /// Turning a clipboard off counts until the app quits, even if this fails.
    pub(crate) fn save(
        &self,
        shown: Option<&ClientStoreData>,
        changes: &[Change],
    ) -> std::io::Result<Saved> {
        let mut written = self.write(shown, changes);
        let mut unsaved_off = self.unsaved_off.lock();
        if let Ok((_, made_up)) = &written {
            unsaved_off.retain(|id, _| !made_up.contains(id));
        }
        for (index, change) in changes.iter().enumerate() {
            let done = written.as_ref().is_ok_and(|(saved, _)| saved.results[index].is_ok());
            if done && let Some(id) = change.decides() {
                unsaved_off.remove(id);
            } else if let Change::Clipboard { host_id, grants, enabled: false } = change {
                unsaved_off.insert(host_id.clone(), grants.clone());
            }
        }
        drop(unsaved_off);
        if let Ok((saved, _)) = &mut written {
            self.keep_off(&mut saved.data);
        }
        written.map(|(saved, _)| saved)
    }

    /// Also returns the devices whose clipboard this turned off afterwards.
    fn write(
        &self,
        shown: Option<&ClientStoreData>,
        changes: &[Change],
    ) -> std::io::Result<(Saved, Vec<String>)> {
        let _lock = self.lock()?;
        if !self.file_path.symlink_metadata()?.is_file() {
            return Err(std::io::Error::other("Expected a pairing file"));
        }
        let bytes = fs::read(&self.file_path)?;
        let saved = self.parse(&bytes)?;
        let listed = shown.is_none_or(|shown| {
            let mut shown = shown.clone();
            self.keep_off(&mut shown);
            same_list(&shown, &saved)
        });

        // Keep unknown fields written by other clients on the remaining devices.
        let original: serde_json::Value = serde_json::from_slice(&bytes)?;
        let mut json = original.clone();
        if json.get("hosts").is_none() {
            json["hosts"] = serde_json::Value::Array(Vec::new());
        }
        let hosts = json["hosts"]
            .as_array_mut()
            .ok_or_else(|| std::io::Error::other("Invalid host list"))?;
        // Every save also makes up for the closes that could not be saved.
        let made_up: Vec<String> = {
            let unsaved_off = self.unsaved_off.lock();
            let same = |host: &&PairedHostRecord| {
                unsaved_off.get(&host.host_id).is_some_and(|grants| grants.contains(&Grant::of(host)))
            };
            for (value, _) in hosts.iter_mut().zip(&saved.hosts).filter(|(_, host)| same(host)) {
                value["clipboardEnabled"] = false.into();
            }
            saved.hosts.iter().filter(same).map(|host| host.host_id.clone()).collect()
        };
        let results = changes.iter().map(|change| change.apply(hosts, listed)).collect();
        let next = serde_json::to_vec_pretty(&json)?;
        let mut data: ClientStoreData = serde_json::from_slice(&next)?;
        for host in &mut data.hosts {
            host.cert_fingerprint = normalize_fingerprint(&host.cert_fingerprint);
        }
        if json != original {
            self.write_json(&next, Some(&bytes))?;
        }
        Ok((Saved { data, results }, made_up))
    }
}

#[cfg(test)]
mod pairing_races {
    use super::*;
    use std::process::Command;

    const CHILD: &str = "DESKPANE_PAIRING_RACE_CHILD";

    fn write(
        store: &PairingStore,
        current: &ClientStoreData,
        operation: &str,
    ) -> std::io::Result<ClientStoreData> {
        match operation {
            "replace" => {
                let mut replacement = current.hosts[0].clone();
                replacement.auth_token = "new".into();
                store.upsert_host(replacement, current)
            }
            "rename" => store.rename_host("b", "Renamed", current),
            "settings" => store.set_clipboard(&current.hosts[1], true),
            "add" => {
                let mut extra = current.hosts[1].clone();
                extra.host_id = "c".into();
                store.upsert_host(extra, current)
            }
            "a" | "b" => store.remove_host(operation, current),
            _ => unreachable!(),
        }
    }

    #[test]
    fn unpair_serializes_competing_processes() {
        // Run the second writer exactly between validation and replacement.
        // It sees the old file, but must fail to acquire the first writer's lock.
        if let Ok(operation) = std::env::var(CHILD) {
            let store = PairingStore::new(PathBuf::from("race.json"));
            let snapshot = store.load();
            assert_eq!(snapshot.hosts.len(), 2);
            let result = write(&store, &snapshot, &operation);
            assert!(matches!(result, Err(err) if err.kind() == std::io::ErrorKind::WouldBlock));
            assert!(store.load() == snapshot);
            println!("writer blocked");
            return;
        }

        for (first, second) in [
            ("a", "b"),
            ("a", "replace"),
            ("replace", "a"),
            ("a", "rename"),
            ("a", "settings"),
            ("a", "add"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("race.json");
            let mut store = PairingStore::new(path.clone());
            let mut snapshot = store.load();
            for id in ["a", "b"] {
                let host = PairedHostRecord {
                    host_id: id.into(),
                    host_name: "Twin".into(),
                    address: "192.0.2.1".into(),
                    port: 1,
                    cert_fingerprint: String::new(),
                    auth_token: "original".into(),
                    clipboard_enabled: false,
                    selected_display_id: None,
                    client_id: None,
                    wake_interfaces: Vec::new(),
                    power_capable: None,
                };
                snapshot = store.upsert_host(host, &snapshot).unwrap();
            }
            let cwd = dir.path().to_owned();
            store.before_replace = Some(Box::new(move || {
                let output = Command::new(std::env::current_exe().unwrap())
                    .args([
                        "--exact",
                        "model::store::pairing_races::unpair_serializes_competing_processes",
                        "--nocapture",
                    ])
                    .current_dir(&cwd)
                    .env(CHILD, second)
                    .output()
                    .unwrap();
                assert!(output.status.success(), "expected lock contention for {second}");
                assert!(String::from_utf8_lossy(&output.stdout).contains("writer blocked"));
            }));
            let committed = write(&store, &snapshot, first).unwrap();
            let mut expected = snapshot.clone();
            if first == "a" {
                expected.hosts.remove(0);
            } else {
                expected.hosts[0].auth_token = "new".into();
            }
            assert!(committed == expected);
            let reopened = PairingStore::new(path);
            let retried = write(&reopened, &snapshot, second);
            if second == "settings" {
                // One switch of the same pairing does not depend on the rest.
                expected.hosts[0].clipboard_enabled = true;
                assert!(retried.unwrap() == expected);
            } else {
                assert!(retried.is_err());
            }
            assert!(reopened.load() == expected);
        }
    }
}

#[test]
fn unpair_preserves_other_fields_and_fences_stale_writers() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("client_hosts.json");
    let store = PairingStore::new(path.clone());
    let saved = serde_json::json!({
        "clientId": "test", "clientName": "Client", "future": 1,
        "hosts": [
            {"hostId":"a", "hostName":"Twin", "address":"192.0.2.1", "port":1,
             "certFingerprint":"AB:CD", "authToken":"fixture"},
            {"hostId":"b", "hostName":"Twin", "address":"192.0.2.2", "port":2,
             "certFingerprint":"EF:89", "authToken":"fixture", "future":true}
        ]
    });
    fs::write(&path, saved.to_string()).unwrap();
    let before = store.load();
    let stale = before.hosts[0].clone();
    let after = store.remove_host("a", &before).unwrap();
    assert_eq!(after.hosts, before.hosts[1..]);
    assert!(store.set_clipboard(&stale, true).is_err());
    assert!(store.set_display(&stale, "screen").is_err());
    for snapshot in [&before, &after] {
        assert!(store.remove_host("a", snapshot).is_err());
    }
    let mut expected = saved.clone();
    expected["hosts"].as_array_mut().unwrap().remove(0);
    let saved: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(saved, expected);
    let mut live = after.hosts[0].clone();
    live.clipboard_enabled = true;
    let updated = store.set_clipboard(&live, true).unwrap();
    assert_eq!(updated.hosts, [live]);
    assert!(store.remove_host("b", &updated).unwrap().hosts.is_empty());
    assert!(PairingStore::new(path).load().hosts.is_empty());
}

#[test]
fn unpair_rejects_missing_replaced_and_ambiguous_pairings() {
    let dir = tempfile::tempdir().unwrap();
    let store = PairingStore::new(dir.path().join("pairs.json"));
    let host = PairedHostRecord {
        host_id: "test".into(),
        host_name: "Twin".into(),
        address: "192.0.2.1".into(),
        port: 1,
        cert_fingerprint: String::new(),
        auth_token: "fixture".into(),
        clipboard_enabled: false,
        selected_display_id: None,
        client_id: None,
        wake_interfaces: Vec::new(),
        power_capable: None,
    };
    let original = store.upsert_host(host.clone(), &store.load()).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let permissions = fs::metadata(dir.path()).unwrap().permissions();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o500)).unwrap();
        // Privileged test runners can still write to a read-only directory.
        let blocked = tempfile::tempfile_in(dir.path()).is_err();
        let result = blocked.then(|| store.remove_host("test", &original));
        fs::set_permissions(dir.path(), permissions).unwrap();
        if let Some(result) = result {
            assert!(result.is_err());
            assert_eq!(store.load(), original);
        }
    }
    fs::remove_file(store.path()).unwrap();
    assert!(store.remove_host("test", &original).is_err());
    assert!(!store.path().exists());
    let mut changed = original.clone();
    changed.hosts[0].auth_token = "replacement".into();
    fs::write(store.path(), serde_json::to_vec(&changed).unwrap()).unwrap();
    assert!(store.remove_host("test", &original).is_err());
    assert_eq!(store.load(), changed);
    changed.hosts.push(host);
    fs::write(store.path(), serde_json::to_vec(&changed).unwrap()).unwrap();
    assert!(store.remove_host("test", &changed).is_err());
    assert_eq!(store.load(), changed);
}

#[test]
fn an_unsaved_close_reaches_only_the_same_pairing_later() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pairs.json");
    let host = |id: &str| serde_json::json!({
        "hostId": id, "hostName": id, "address": "192.0.2.1", "port": 1,
        "certFingerprint": "AB:CD", "authToken": "fixture", "clipboardEnabled": true, "future": id
    });
    let file = serde_json::json!({"clientId": "test", "clientName": "Client", "hosts": [host("a"), host("b")]});
    fs::write(&path, file.to_string()).unwrap();
    let saved = || -> serde_json::Value { serde_json::from_slice(&fs::read(&path).unwrap()).unwrap() };
    let on = |data: ClientStoreData| -> Vec<_> { data.hosts.iter().map(|h| h.clipboard_enabled).collect() };
    let (store, other) = (PairingStore::new(path.clone()), PairingStore::new(path.clone()));
    let first = store.load().hosts[0].clone();
    let retry = |store: &PairingStore| store.save(None, &[]);
    let refuse = || {
        let busy = other.lock().unwrap();
        assert!(store.set_clipboard(&first, false).is_err());
        assert!(retry(&store).is_err());
        drop(busy);
        assert!(store.has_unsaved_off("a"));
        assert!(!store.reload().unwrap().hosts[0].clipboard_enabled);
        assert_eq!(saved()["hosts"][0]["clipboardEnabled"], true);
    };

    // Another client changes the list. Trying again keeps all of that.
    refuse();
    other.rename_host("b", "Renamed", &other.load()).unwrap();
    retry(&store).unwrap();
    assert!(!store.has_unsaved_off("a"));
    let mut expected = file.clone();
    expected["hosts"][0]["clipboardEnabled"] = false.into();
    expected["hosts"][1]["hostName"] = "Renamed".into();
    assert_eq!(saved(), expected);

    // Nobody saw the replacement here, so it stays as the other client saved
    // it. This app still shares nothing until the user turns it on.
    other.set_clipboard(&first, true).unwrap();
    refuse();
    let mut replacement = first.clone();
    replacement.auth_token = "replacement".into();
    replacement.clipboard_enabled = true;
    other.upsert_host(replacement.clone(), &other.load()).unwrap();
    let replaced = saved();
    retry(&store).unwrap();
    assert!(store.set_clipboard(&first, false).is_err());
    assert!(store.set_clipboard(&first, true).is_err());
    assert_eq!(saved(), replaced);
    assert_eq!(on(store.load()), [false, true]);
    assert_eq!(on(store.set_clipboard(&replacement, true).unwrap()), [true, true]);

    // A removed pairing does not come back.
    let current = store.load();
    let busy = other.lock().unwrap();
    assert!(store.set_clipboard(&replacement, false).is_err());
    drop(busy);
    other.remove_host("a", &current).unwrap();
    retry(&store).unwrap();
    assert!(store.set_clipboard(&replacement, false).is_err());
    assert_eq!(store.load().hosts, current.hosts[1..]);
}

/// Separate lightweight local history store (`~/.deskpane/client_sessions.json`) so we never
/// modify the Swift-compatible `client_hosts.json` schema.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionHistoryEntry {
    pub host_id: String,
    pub host_name: String,
    pub started_at_unix: i64,
    pub duration_secs: u64,
    pub mode_label: String, // Stable mode ID. Older records contain the original label.
}

pub struct SessionHistoryStore {
    file_path: PathBuf,
}

impl SessionHistoryStore {
    pub fn new(file_path: PathBuf) -> Self {
        Self { file_path }
    }

    pub fn default_path() -> PathBuf {
        crate::platform::profile_dir().join("client_sessions.json")
    }

    pub fn open_default() -> Self {
        Self::new(Self::default_path())
    }

    pub fn load(&self) -> Vec<SessionHistoryEntry> {
        fs::read_to_string(&self.file_path)
            .ok()
            .and_then(|s| serde_json::from_str::<Vec<SessionHistoryEntry>>(&s).ok())
            .unwrap_or_default()
    }

    pub fn record(&self, entry: SessionHistoryEntry) {
        if is_visit(&entry.host_id) {
            return;
        }
        let mut list = self.load();
        list.insert(0, entry);
        list.truncate(50);
        if let Some(parent) = self.file_path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        if let Ok(json) = serde_json::to_string_pretty(&list) {
            let _ = fs::write(&self.file_path, json);
        }
    }
}

/// Default for a boolean choice that was on before the field existed.
fn default_true() -> bool {
    true
}

/// Reads a value this version does not know, such as a choice added by a newer
/// one, as the default of that field instead of failing the whole file.
pub(super) fn or_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::de::DeserializeOwned + Default,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    Ok(serde_json::from_value(value).unwrap_or_default())
}

/// Reads a JSON object entry-by-entry, dropping individual entries whose values
/// are unknown to this version instead of failing the whole preferences file.
pub(super) fn lossy_map<'de, D, T>(deserializer: D) -> Result<HashMap<String, T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::de::DeserializeOwned,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    let Some(map) = value.as_object() else {
        return Ok(HashMap::new());
    };
    let mut out = HashMap::with_capacity(map.len());
    for (k, v) in map {
        if let Ok(parsed) = serde_json::from_value::<T>(v.clone()) {
            out.insert(k.clone(), parsed);
        }
    }
    Ok(out)
}

/// Only durable user choices belong here. Never restore a live connection,
/// permissions, or input ownership from the previous session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct DevicePreferences {
    #[serde(deserialize_with = "or_default")]
    pub source: VideoSourcePreference,
    /// Keep the binding even if the user switches to network while unplugged.
    pub capture_id: Option<String>,
    pub capture_name: Option<String>,
    #[serde(deserialize_with = "or_default")]
    pub sync_mode: SyncModePolicy,
    pub audio: DeviceAudio,
    /// Only used for audio sent by this Host over the network.
    #[serde(deserialize_with = "or_default")]
    pub audio_quality: NetworkAudioQuality,
    pub hide_cursor: bool,
    pub forward_shortcuts: bool,
    /// Pass on a gamepad connected to this computer while controlling.
    pub gamepad: bool,
    pub relative_mouse: bool,
    pub auto_reconnect: bool,
    pub original_scale: bool,
    pub brightness_percent: u8,
    pub show_stats: bool,
    #[serde(deserialize_with = "or_default")]
    pub stats_overlay: crate::model::stats_overlay::StatsOverlayPreferences,
    /// Prefer HEVC 4:4:4 full-chroma streaming during Office scenes (default off).
    pub office_chroma_444: bool,
    /// Present decoded video only on a display refresh cycle. Off submits
    /// each new decoded frame immediately on macOS; files written before
    /// this choice existed default to on.
    #[serde(default = "default_true")]
    pub vsync: bool,
}

impl Default for DevicePreferences {
    fn default() -> Self {
        Self {
            source: VideoSourcePreference::Auto,
            capture_id: None,
            capture_name: None,
            sync_mode: SyncModePolicy::Auto,
            audio: DeviceAudio::default(),
            audio_quality: NetworkAudioQuality::Auto,
            hide_cursor: true,
            forward_shortcuts: true,
            gamepad: true,
            relative_mouse: false,
            auto_reconnect: false,
            original_scale: false,
            brightness_percent: 100,
            show_stats: false,
            stats_overlay: Default::default(),
            office_chroma_444: false,
            vsync: true,
        }
    }
}

impl DevicePreferences {
    pub fn choose_source(&mut self, device: Option<(&str, &str, bool)>) {
        self.source = match device {
            Some((id, name, remember_input)) => {
                if remember_input {
                    self.capture_id = Some(id.into());
                    self.capture_name = Some(name.into());
                }
                VideoSourcePreference::LocalDevice {
                    device_id: id.into(),
                }
            }
            None => VideoSourcePreference::NetworkIroh,
        };
    }
}

/// Auto and PCM both fall back to Opus unless the two ends confirm a LAN path.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum NetworkAudioQuality {
    #[default]
    Auto,
    Pcm,
    Opus,
    OpusHigh,
}

impl NetworkAudioQuality {
    pub fn format(self, local: bool, remote: bool) -> (deskpane_protocol::AudioCodec, u32) {
        use deskpane_protocol::{AudioCodec::Opus, StartAudioStream};
        match self {
            Self::Auto | Self::Pcm => StartAudioStream::auto_format(local, remote),
            Self::Opus => (Opus, 128_000),
            Self::OpusHigh => (Opus, 256_000),
        }
    }
}

#[test]
fn audio_requires_both_path_checks() {
    use NetworkAudioQuality::*;
    use deskpane_protocol::AudioCodec;
    for mode in [Auto, Pcm] {
        assert_eq!(mode.format(true, true), (AudioCodec::PcmS16le, 1_536_000));
        for (local, remote) in [(false, false), (false, true), (true, false)] {
            assert_eq!(mode.format(local, remote), (AudioCodec::Opus, 128_000));
        }
    }
    assert_eq!(Opus.format(true, true), (AudioCodec::Opus, 128_000));
    assert_eq!(OpusHigh.format(true, true), (AudioCodec::Opus, 256_000));
}

#[test]
fn vsync_defaults_on_for_profiles_written_before_the_switch() {
    assert!(DevicePreferences::default().vsync);
    let legacy = serde_json::from_str::<DevicePreferences>("{}").unwrap();
    assert!(legacy.vsync);
    let off = serde_json::from_str::<DevicePreferences>(r#"{"vsync":false}"#).unwrap();
    assert!(!off.vsync);
    let round_trip: DevicePreferences =
        serde_json::from_str(&serde_json::to_string(&off).unwrap()).unwrap();
    assert_eq!(round_trip, off);
}

#[test]
fn failed_language_save_preserves_selection_across_restart() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("prefs.json");
    let store = ClientPrefsStore::new(file.clone());
    let mut prefs = store.load();
    for (saved, requested) in [
        ("", "zh-Hans"),
        ("zh-Hans", "zh-Hant"),
        ("zh-Hant", "en"),
        ("en", ""),
    ] {
        store.save_language(&mut prefs, saved).unwrap();
        // A file cannot be a parent directory, even for a privileged test user.
        let blocked = ClientPrefsStore::new(file.join("blocked"));
        assert!(blocked.save_language(&mut prefs, requested).is_err());
        assert_eq!(prefs.language, saved);
        assert_eq!(store.load().language, saved);
        // A later, unrelated preferences write must not persist the rejected tag.
        store.save(&prefs).unwrap();
        prefs = ClientPrefsStore::new(file.clone()).load();
        assert_eq!(prefs.language, saved);
        store.save_language(&mut prefs, requested).unwrap();
        assert_eq!(store.load().language, requested);
    }
}

#[test]
fn audio_quality_is_per_host_and_old_files_still_load() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("prefs.json");
    std::fs::write(
        &file,
        r#"{"videoLimitsMbps":{"a":12},"hostProfiles":{"a":{"showStats":true},"b":{}}}"#,
    )
    .unwrap();
    let store = ClientPrefsStore::new(file);
    let mut prefs = store.load();
    assert!(prefs.language.is_empty());
    prefs.language = "zh-Hant".into();
    assert_eq!(prefs.profile(Some("a")).audio_quality, NetworkAudioQuality::Auto);
    prefs.profile_mut(Some("a")).audio_quality = NetworkAudioQuality::OpusHigh;
    store.save(&prefs).unwrap();
    let loaded = store.load();
    assert_eq!(loaded, prefs);
    assert_eq!(loaded.profile(Some("b")).audio_quality, NetworkAudioQuality::Auto);
    assert!(loaded.profile(Some("a")).show_stats);
    assert_eq!(loaded.video_limits_mbps["a"], 12);
    assert!(loaded.video_start_mbps.is_empty());
}

#[test]
fn legacy_manual_video_limits_load_unchanged_alongside_auto_start_overrides() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("prefs.json");
    // Legacy prefs file saved before videoStartMbps existed.
    std::fs::write(&file, r#"{"videoLimitsMbps":{"manual-host":35}}"#).unwrap();
    let store = ClientPrefsStore::new(file);
    let mut prefs = store.load();
    assert_eq!(prefs.video_limits_mbps.get("manual-host"), Some(&35));
    assert!(prefs.video_start_mbps.is_empty());

    // Saving a custom Auto starting reference on another host never touches the legacy manual limit.
    prefs.video_start_mbps.insert("auto-host".into(), 95);
    store.save(&prefs).unwrap();
    let reloaded = store.load();
    assert_eq!(reloaded.video_limits_mbps.get("manual-host"), Some(&35));
    assert_eq!(reloaded.video_start_mbps.get("auto-host"), Some(&95));
    assert_eq!(reloaded.video_limits_mbps.get("auto-host"), None);
}

#[test]
fn office_chroma_444_is_per_device_defaults_off_and_loads_legacy_prefs() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("prefs.json");
    // Legacy prefs file without officeChroma444 field.
    std::fs::write(
        &file,
        r#"{"hostProfiles":{"host-a":{"showStats":true},"host-b":{}}}"#,
    )
    .unwrap();
    let store = ClientPrefsStore::new(file);
    let mut prefs = store.load();
    assert!(!prefs.profile(Some("host-a")).office_chroma_444);
    assert!(!prefs.profile(Some("host-b")).office_chroma_444);

    // Enable only on host-a; host-b remains default off across restart.
    prefs.profile_mut(Some("host-a")).office_chroma_444 = true;
    store.save(&prefs).unwrap();
    let reloaded = store.load();
    assert!(reloaded.profile(Some("host-a")).office_chroma_444);
    assert!(!reloaded.profile(Some("host-b")).office_chroma_444);
}

#[test]
fn unpairing_forgets_every_setting_of_that_device_only() {
    use crate::model::stats_overlay::{StatsMode, StatsPosition};
    let dir = tempfile::tempdir().unwrap();
    let store = ClientPrefsStore::new(dir.path().join("prefs.json"));
    let fill = |ids: &[&str]| {
        let mut prefs = ClientPrefsData { language: "en".into(), ..Default::default() };
        prefs.local_preview = Some(DevicePreferences::default());
        for id in ids {
            prefs.video_limits_mbps.insert(id.to_string(), 40);
            prefs.video_start_mbps.insert(id.to_string(), 95);
            prefs.set_frame_rate(id, crate::model::frame_rate::FrameRate::Custom(75));
            prefs.frame_rates.insert(id.to_string(), crate::model::frame_rate::LegacyFrameRate::Double);
            prefs.virtual_display_layouts.insert(id.to_string(), deskpane_protocol::VirtualDisplayLayout::Extend);
            prefs.virtual_displays.insert(id.to_string(), VirtualDisplayPreference { enabled: true, ..Default::default() });
            let mut profile = DevicePreferences { office_chroma_444: true, ..Default::default() };
            profile.set_stats_mode(StatsMode::Detailed);
            profile.set_stats_position(StatsPosition::TopLeft);
            prefs.host_profiles.insert(id.to_string(), profile);
        }
        prefs
    };
    let mut prefs = fill(&["gone", "kept"]);
    prefs.forget_host("gone");
    store.save(&prefs).unwrap();
    assert!(!fs::read_to_string(dir.path().join("prefs.json")).unwrap().contains("gone"));
    assert_eq!(store.load(), fill(&["kept"]));

    // Pairing it again starts with the defaults.
    let host = PairedHostRecord {
        host_id: "gone".into(), host_name: "Test".into(), address: "192.0.2.1".into(), port: 1,
        cert_fingerprint: String::new(), auth_token: "fixture".into(),
        clipboard_enabled: true, selected_display_id: None, client_id: None,
        wake_interfaces: Vec::new(),
        power_capable: None,
    };
    prefs.initialize_profiles(&[host], Default::default());
    assert_eq!(prefs.profile(Some("gone")).stats_mode(), StatsMode::Off);
    assert_eq!(prefs.profile(Some("gone")).stats_position(), StatsPosition::BottomRight);
}

#[test]
fn virtual_display_prefs_migrate_legacy_layouts_without_overwriting_new_entries() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("prefs.json");
    std::fs::write(
        &file,
        r#"{
            "virtualDisplayLayouts": { "old": "extend", "both": "mirror" },
            "virtualDisplays": { "both": { "enabled": true, "mode": { "width": 2560, "height": 1440, "refresh_hz": 120 }, "layout": "replace_only" } }
        }"#,
    )
    .unwrap();
    let store = ClientPrefsStore::new(file);
    let prefs = store.load();
    assert_eq!(
        prefs.virtual_display_pref("old"),
        VirtualDisplayPreference {
            enabled: false,
            mode: deskpane_protocol::DisplayMode::new(1920, 1080, 60),
            layout: deskpane_protocol::VirtualDisplayLayout::Extend,
        }
    );
    assert_eq!(
        prefs.virtual_display_pref("both"),
        VirtualDisplayPreference {
            enabled: true,
            mode: deskpane_protocol::DisplayMode::new(2560, 1440, 120),
            layout: deskpane_protocol::VirtualDisplayLayout::ReplaceOnly,
        }
    );
    assert_eq!(prefs.virtual_display_pref("missing"), VirtualDisplayPreference::default());
}

#[test]
fn retired_auto_replace_never_disables_a_monitor_by_default() {
    use deskpane_protocol::VirtualDisplayLayout::{Mirror, ReplaceOnly};
    let mut prefs: ClientPrefsData = serde_json::from_str(r#"{
        "virtualDisplayLayouts": {"old":"replace", "off":"replace_only"},
        "virtualDisplays": {"saved":{"layout":"replace","enabled":true}}
    }"#).unwrap();
    assert!(prefs.migrate_virtual_displays());
    assert!(!prefs.migrate_virtual_displays());
    for id in ["old", "saved", "new"] {
        assert_eq!(prefs.virtual_display_pref(id).layout, Mirror);
    }
    assert!(prefs.virtual_display_pref("saved").enabled);
    assert_eq!(prefs.virtual_display_pref("off").layout, ReplaceOnly);
}

#[test]
fn corrupt_preferences_are_backed_up_once_and_edits_survive_restart() {
    use crate::model::frame_rate::FrameRate;
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("client_prefs.json");
    let store = ClientPrefsStore::new(file.clone());
    let broken: &[&[u8]] = &[br#"{"language":"en","frameRateCaps":{"h":{"custom":1e400}}}"#, b"{", &[0xff, 0]];
    for raw in broken {
        fs::write(&file, raw).unwrap();
        assert_eq!(store.read_language(), "");
        assert_eq!(fs::read(&file).unwrap(), *raw);
        let mut prefs = store.load();
        assert!(store.take_recovery_notice());
        assert!(!store.take_recovery_notice());
        prefs.set_frame_rate("h", FrameRate::Custom(75));
        store.save(&prefs).unwrap();
        let restarted = ClientPrefsStore::new(file.clone());
        assert_eq!(restarted.load().frame_rate("h"), FrameRate::Custom(75));
        assert!(!restarted.take_recovery_notice());
    }
    let backups: Vec<_> = fs::read_dir(dir.path()).unwrap()
        .map(|entry| entry.unwrap().path()).filter(|p| p != &file)
        .map(|p| fs::read(p).unwrap()).collect();
    assert_eq!(backups.len(), broken.len());
    assert!(broken.iter().all(|raw| backups.iter().any(|bytes| bytes == raw)));
}

#[test]
fn temporary_read_error_retries_before_edit_and_preserves_unrelated_preferences() {
    use crate::model::frame_rate::FrameRate;
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("prefs.json");
    fs::create_dir(&file).unwrap(); // A directory fails even with elevated privileges.
    let store = ClientPrefsStore::new(file.clone());
    let mut prefs = store.load();
    assert!(store.save(&prefs).is_err());
    assert!(store.save_language(&mut prefs, "en").is_err());
    assert!(file.is_dir());
    fs::remove_dir(&file).unwrap();
    fs::write(&file, r#"{"language":"zh-Hant","frameRates":{"k":"double"},"skipUpdateCheck":true}"#).unwrap();
    store.update(&mut prefs, |p| p.set_frame_rate("h", FrameRate::Custom(75))).unwrap();
    assert_eq!(prefs.language, "zh-Hant");
    assert!(prefs.skip_update_check);
    assert_eq!(prefs.frame_rate("k"), FrameRate::Double);
    assert_eq!(prefs.frame_rate("h"), FrameRate::Custom(75));
    assert_eq!(store.load(), prefs);
    assert!(!store.take_recovery_notice());
}

#[test]
fn invalid_cap_entries_do_not_reset_other_settings() {
    use crate::model::frame_rate::FrameRate;
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("prefs.json");
    let store = ClientPrefsStore::new(file.clone());
    for (number, expected) in [("14", FrameRate::Custom(15)), ("481", FrameRate::Custom(480)),
        ("75", FrameRate::Custom(75)), ("-1", FrameRate::Double), ("65536", FrameRate::Double),
        ("true", FrameRate::Double), ("1.4", FrameRate::Double)] {
        let raw = r#"{"language":"en","frameRates":{"h":"double"},"frameRateCaps":{"h":{"custom":N},"k":"half"}}"#;
        fs::write(&file, raw.replace('N', number)).unwrap();
        let prefs = store.load();
        assert_eq!(prefs.language, "en");
        assert_eq!(prefs.frame_rate("h"), expected);
        assert_eq!(prefs.frame_rate("k"), FrameRate::Half);
        store.save(&prefs).unwrap();
    }
}

#[test]
fn frame_rate_caps_stay_safe_for_rc5_downgrade_and_inherit_legacy_settings() {
    use crate::model::frame_rate::FrameRate;
    use crate::model::stats_overlay::{StatsPosition, StatsMode};

    // Independent subset of the rc.5 reader, including the strict frameRates enum.
    #[derive(Debug, PartialEq, Eq, Deserialize)]
    #[serde(rename_all = "snake_case")]
    enum LegacyFrameRate { Auto, Higher, Double }

    #[derive(Debug, Default, PartialEq, Eq, Deserialize)]
    #[serde(rename_all = "camelCase")]
    enum OldPosition { TopLeft, TopCenter, TopRight, BottomLeft, BottomCenter, #[default] BottomRight }

    #[derive(Debug, Default, PartialEq, Eq, Deserialize)]
    #[serde(default)]
    struct OldOverlay {
        #[serde(deserialize_with = "or_default")]
        position: OldPosition,
        level: String,
    }

    #[derive(Debug, Default, PartialEq, Eq, Deserialize)]
    #[serde(default, rename_all = "camelCase")]
    struct OldProfile {
        brightness_percent: u8,
        stats_overlay: OldOverlay,
    }

    #[derive(Debug, PartialEq, Eq, Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Rc5Prefs {
        #[serde(default)]
        language: String,
        #[serde(default)]
        video_limits_mbps: HashMap<String, u16>,
        #[serde(default)]
        frame_rates: HashMap<String, LegacyFrameRate>,
        #[serde(default)]
        host_profiles: HashMap<String, OldProfile>,
    }

    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("prefs.json");
    // 1. Existing rc.5 preferences automatically carry over.
    std::fs::write(
        &file,
        r#"{
            "language": "zh-Hans",
            "videoLimitsMbps": { "host-legacy": 30 },
            "frameRates": { "host-legacy": "higher", "host-double": "double" },
            "hostProfiles": { "host-legacy": { "showStats": true, "brightnessPercent": 80 } }
        }"#,
    )
    .unwrap();
    let store = ClientPrefsStore::new(file.clone());
    let mut prefs = store.load();
    assert_eq!(prefs.frame_rate("host-legacy"), FrameRate::Higher);
    assert_eq!(prefs.frame_rate("host-double"), FrameRate::Double);
    assert_eq!(prefs.frame_rate("host-new"), FrameRate::Auto);

    // 2. Saving 0.5x and Custom writes them only to frameRateCaps, never frameRates.
    for (id, position) in [("host-half", StatsPosition::LeftCenter), ("host-custom", StatsPosition::RightCenter)] {
        let profile = prefs.host_profiles.entry(id.to_owned()).or_default();
        profile.set_stats_position(position);
        profile.set_stats_mode(StatsMode::Detailed);
    }
    prefs.set_frame_rate("host-half", FrameRate::Half);
    prefs.set_frame_rate("host-custom", FrameRate::Custom(75));
    // Switching a previously legacy host to Custom removes its legacy frameRates entry.
    prefs.set_frame_rate("host-double", FrameRate::Custom(90));
    store.save(&prefs).unwrap();

    // 3. Reloading in the new client preserves every host setting.
    let reloaded = store.load();
    assert_eq!(reloaded.frame_rate("host-legacy"), FrameRate::Higher);
    assert_eq!(reloaded.frame_rate("host-half"), FrameRate::Half);
    assert_eq!(reloaded.frame_rate("host-custom"), FrameRate::Custom(75));
    assert_eq!(reloaded.frame_rate("host-double"), FrameRate::Custom(90));
    assert!(!reloaded.frame_rates.contains_key("host-half"));
    assert!(!reloaded.frame_rates.contains_key("host-custom"));
    assert!(!reloaded.frame_rates.contains_key("host-double"));

    // 4. Downgrading to v0.2.3-rc.5 still parses cleanly without losing ANY other preference.
    let raw = std::fs::read_to_string(&file).unwrap();
    let rc5: Rc5Prefs = serde_json::from_str(&raw).expect("rc.5 must parse saved prefs");
    assert_eq!(rc5.language, "zh-Hans");
    assert_eq!(rc5.video_limits_mbps.get("host-legacy"), Some(&30));
    assert_eq!(rc5.frame_rates.get("host-legacy"), Some(&LegacyFrameRate::Higher));
    assert_eq!(rc5.host_profiles["host-legacy"].brightness_percent, 80);

    for id in ["host-half", "host-custom"] {
        assert_eq!(rc5.host_profiles[id].stats_overlay.position, OldPosition::BottomRight);
        assert_eq!(rc5.host_profiles[id].stats_overlay.level, "detailed");
    }

    // 5. Unknown future values inside frameRateCaps or frameRates never reset the file.
    std::fs::write(
        &file,
        r#"{
            "language": "zh-Hant",
            "frameRates": { "bad": "future_variant", "ok": "double" },
            "frameRateCaps": { "bad": "future_variant", "ok_custom": { "custom": 75 } }
        }"#,
    )
    .unwrap();
    let future = store.load();
    assert_eq!(future.language, "zh-Hant");
    assert_eq!(future.frame_rate("bad"), FrameRate::Auto);
    assert_eq!(future.frame_rate("ok"), FrameRate::Double);
    assert_eq!(future.frame_rate("ok_custom"), FrameRate::Custom(75));
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum CaptureInput {
    #[default]
    Auto,
    Off,
    Device(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct DeviceAudio {
    pub muted: bool,
    pub volume_percent: u8,
    pub mute_inactive: bool,
    #[serde(deserialize_with = "or_default")]
    pub input: CaptureInput,
    pub output_uid: Option<String>,
}

impl Default for DeviceAudio {
    fn default() -> Self {
        Self {
            muted: false,
            volume_percent: 100,
            mute_inactive: false,
            input: CaptureInput::Auto,
            output_uid: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct VirtualDisplayPreference {
    pub enabled: bool,
    pub mode: deskpane_protocol::DisplayMode,
    pub layout: deskpane_protocol::VirtualDisplayLayout,
}

impl Default for VirtualDisplayPreference {
    fn default() -> Self {
        Self {
            enabled: false,
            mode: deskpane_protocol::DisplayMode::new(1920, 1080, 60),
            layout: deskpane_protocol::VirtualDisplayLayout::Mirror,
        }
    }
}

/// Separate lightweight local client preferences (`~/.deskpane/client_prefs.json`) so we never
/// modify the Swift-compatible `client_hosts.json` schema.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClientPrefsData {
    /// Empty follows the system. Other values are BCP 47 tags.
    #[serde(default)]
    pub language: String,
    /// Also honor the previous opt-out for in-memory frosted previews.
    #[serde(default)]
    pub skip_last_picture: bool,
    /// Only look for new releases when asked.
    #[serde(default)]
    pub skip_update_check: bool,
    #[serde(default, deserialize_with = "or_default")]
    pub video_source_preference: VideoSourcePreference,
    #[serde(default, deserialize_with = "or_default")]
    pub sync_mode_policy: SyncModePolicy,
    #[serde(default)]
    pub video_limits_mbps: std::collections::HashMap<String, u16>,
    #[serde(default)]
    pub video_start_mbps: std::collections::HashMap<String, u16>,
    #[serde(default, deserialize_with = "lossy_map")]
    pub frame_rates: std::collections::HashMap<String, super::frame_rate::LegacyFrameRate>,
    /// Per-host frame rate cap supporting 0.5x, 1x, 1.5x, 2x, and custom fps.
    /// Kept separate from legacy `frameRates` so older clients (v0.2.3-rc.5)
    /// ignore unknown fields instead of resetting all preferences on downgrade.
    #[serde(default, deserialize_with = "lossy_map")]
    pub frame_rate_caps: std::collections::HashMap<String, super::frame_rate::FrameRate>,
    /// Legacy per-host layout map retained for backward-compatible migration.
    #[serde(default)]
    pub virtual_display_layouts: std::collections::HashMap<String, deskpane_protocol::VirtualDisplayLayout>,
    /// Per-host virtual display intent shared between Settings and Control Center.
    #[serde(default)]
    pub virtual_displays: std::collections::HashMap<String, VirtualDisplayPreference>,
    #[serde(default)]
    pub host_profiles: std::collections::HashMap<String, DevicePreferences>,
    #[serde(default)]
    pub local_preview: Option<DevicePreferences>,
}

impl ClientPrefsData {
    /// Import an old global card binding once, for the old startup target only.
    /// Never copy it onto every machine or let reordering the list reassign it.
    pub fn initialize_profiles(
        &mut self,
        hosts: &[PairedHostRecord],
        legacy_audio: DeviceAudio,
    ) -> bool {
        let first_import = self.local_preview.is_none() && self.host_profiles.is_empty();
        let mut changed = self.local_preview.is_none();
        let defaults = DevicePreferences {
            audio: legacy_audio,
            sync_mode: self.sync_mode_policy,
            ..Default::default()
        };
        self.local_preview.get_or_insert_with(|| DevicePreferences {
            source: if let VideoSourcePreference::LocalDevice { .. } = self.video_source_preference
            {
                self.video_source_preference.clone()
            } else {
                VideoSourcePreference::Auto
            },
            ..defaults.clone()
        });
        for (i, host) in hosts.iter().enumerate() {
            self.host_profiles
                .entry(host.host_id.clone())
                .or_insert_with(|| {
                    changed = true;
                    let source = match &self.video_source_preference {
                        old @ VideoSourcePreference::LocalDevice { .. }
                            if first_import && i == 0 =>
                        {
                            old.clone()
                        }
                        _ if TransportKind::infer_from_address(&host.address)
                            == TransportKind::Iroh =>
                        {
                            VideoSourcePreference::NetworkIroh
                        }
                        _ => VideoSourcePreference::Auto,
                    };
                    let mut prefs = defaults.clone();
                    if let VideoSourcePreference::LocalDevice { device_id } = &source {
                        prefs.capture_id = Some(device_id.clone());
                    }
                    prefs.source = source;
                    prefs
                });
        }
        changed
    }

    pub fn profile(&self, host_id: Option<&str>) -> &DevicePreferences {
        match host_id {
            Some(id) => &self.host_profiles[id],
            None => self
                .local_preview
                .as_ref()
                .expect("initialized local preview"),
        }
    }

    /// Drops every choice saved for a device that is no longer paired. Names
    /// each field without `..`, so that a new one does not compile until it
    /// is decided here whether it belongs to a device.
    pub fn forget_host(&mut self, host_id: &str) {
        let Self {
            language: _,
            skip_last_picture: _,
            skip_update_check: _,
            video_source_preference: _,
            sync_mode_policy: _,
            local_preview: _,
            video_limits_mbps,
            video_start_mbps,
            frame_rates,
            frame_rate_caps,
            virtual_display_layouts,
            virtual_displays,
            host_profiles,
        } = self;
        video_limits_mbps.remove(host_id);
        video_start_mbps.remove(host_id);
        frame_rates.remove(host_id);
        frame_rate_caps.remove(host_id);
        virtual_display_layouts.remove(host_id);
        virtual_displays.remove(host_id);
        // Also the level and position of the performance stats.
        host_profiles.remove(host_id);
    }

    fn hosts_with_choices(&self) -> impl Iterator<Item = &String> {
        self.video_limits_mbps
            .keys()
            .chain(self.video_start_mbps.keys())
            .chain(self.frame_rates.keys())
            .chain(self.frame_rate_caps.keys())
            .chain(self.virtual_display_layouts.keys())
            .chain(self.virtual_displays.keys())
            .chain(self.host_profiles.keys())
    }

    /// Reads the saved per-host frame rate cap, migrating legacy `frameRates`
    /// automatically when no newer `frameRateCaps` entry is present.
    pub fn frame_rate(&self, host_id: &str) -> super::frame_rate::FrameRate {
        if let Some(&rate) = self.frame_rate_caps.get(host_id) {
            return rate.normalized();
        }
        self.frame_rates
            .get(host_id)
            .copied()
            .map(super::frame_rate::FrameRate::from)
            .unwrap_or_default()
    }

    /// Saves a per-host frame rate cap safely without writing unknown variants
    /// into legacy `frameRates` (which would cause v0.2.3-rc.5 to reset all prefs).
    pub fn set_frame_rate(&mut self, host_id: &str, rate: super::frame_rate::FrameRate) {
        let rate = rate.normalized();
        if rate == super::frame_rate::FrameRate::Auto {
            self.frame_rate_caps.remove(host_id);
            self.frame_rates.remove(host_id);
            return;
        }
        self.frame_rate_caps.insert(host_id.to_owned(), rate);
        match rate.to_legacy() {
            Some(legacy) => {
                self.frame_rates.insert(host_id.to_owned(), legacy);
            }
            None => {
                // Never leave or write a value that v0.2.3-rc.5 cannot parse.
                self.frame_rates.remove(host_id);
            }
        }
    }

    pub fn virtual_display_pref(&self, host_id: &str) -> VirtualDisplayPreference {
        if let Some(pref) = self.virtual_displays.get(host_id) {
            return *pref;
        }
        let mut pref = VirtualDisplayPreference::default();
        if let Some(layout) = self.virtual_display_layouts.get(host_id) {
            pref.layout = *layout;
        }
        pref
    }

    /// Migrates legacy `virtualDisplayLayouts` entries into `virtualDisplays`
    /// without overwriting newer explicit preferences.
    pub fn migrate_virtual_displays(&mut self) -> bool {
        let mut changed = false;
        use deskpane_protocol::VirtualDisplayLayout::{Mirror, Replace};
        // Do not turn off a physical display without an explicit choice.
        for layout in self.virtual_display_layouts.values_mut()
            .chain(self.virtual_displays.values_mut().map(|pref| &mut pref.layout))
        {
            if *layout == Replace {
                *layout = Mirror;
                changed = true;
            }
        }
        for (host_id, &layout) in &self.virtual_display_layouts {
            if !self.virtual_displays.contains_key(host_id) {
                self.virtual_displays.insert(
                    host_id.clone(),
                    VirtualDisplayPreference {
                        layout,
                        ..VirtualDisplayPreference::default()
                    },
                );
                changed = true;
            }
        }
        changed
    }

    pub fn profile_mut(&mut self, host_id: Option<&str>) -> &mut DevicePreferences {
        match host_id {
            Some(id) => self
                .host_profiles
                .get_mut(id)
                .expect("initialized paired device"),
            None => self
                .local_preview
                .as_mut()
                .expect("initialized local preview"),
        }
    }
}

pub struct ClientPrefsStore {
    file_path: PathBuf,
    read_failed: AtomicBool,
    preview_opt_out: AtomicBool,
    recovered: AtomicBool,
    /// Devices that `forget` has removed from the file. The preferences in
    /// memory may still have them, and must not bring them back.
    gone: Mutex<HashSet<String>>,
}

impl ClientPrefsStore {
    pub fn new(file_path: PathBuf) -> Self {
        Self {
            file_path,
            read_failed: false.into(),
            preview_opt_out: false.into(),
            recovered: false.into(),
            gone: Mutex::default(),
        }
    }

    pub fn default_path() -> PathBuf {
        crate::platform::profile_dir().join("client_prefs.json")
    }

    pub fn open_default() -> Self {
        Self::new(Self::default_path())
    }

    /// Startup reads the language before the controller can show recovery notices.
    pub fn read_language(&self) -> String {
        fs::read(&self.file_path).ok()
            .and_then(|bytes| serde_json::from_slice::<ClientPrefsData>(&bytes).ok())
            .map(|prefs| prefs.language)
            .unwrap_or_default()
    }

    fn read_or_recover(&self) -> std::io::Result<ClientPrefsData> {
        use std::io::{ErrorKind, Write};
        let bytes = match fs::read(&self.file_path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(ClientPrefsData::default()),
            Err(e) => return Err(e),
        };
        let mut data = match serde_json::from_slice::<ClientPrefsData>(&bytes) {
            Ok(data) => data,
            Err(error) => {
                // Keep a unique, byte-for-byte copy before atomically replacing the
                // original. If any backup step fails, leave the original alone.
                let parent = self.file_path.parent().unwrap_or(Path::new("."));
                let mut backup = tempfile::Builder::new()
                    .prefix("client_prefs.corrupt-").suffix(".json").tempfile_in(parent)?;
                backup.write_all(&bytes)?;
                backup.as_file().sync_all()?;
                backup.keep().map_err(|e| e.error)?;
                tracing::warn!(%error, "backed up corrupt client preferences");
                // The damaged file could have contained an opt-out.
                let defaults = ClientPrefsData { skip_last_picture: true, ..Default::default() };
                self.write(&defaults)?;
                self.recovered.store(true, SeqCst);
                defaults
            }
        };
        data.migrate_virtual_displays();
        Ok(data)
    }

    fn opt_out_file(&self) -> PathBuf {
        self.file_path.with_extension("previews-off")
    }

    /// Only used when writing the main preference failed. A failed read of
    /// either file must never turn automatic capture back on.
    pub(crate) fn defer_preview_opt_out(&self) {
        self.preview_opt_out.store(true, SeqCst);
        let _ = fs::File::create_new(self.opt_out_file());
    }

    pub(crate) fn preview_save_pending(&self) -> bool {
        self.preview_opt_out.load(SeqCst)
    }

    /// The marker is only a fallback. Even if neither write succeeded, keep
    /// trying the main file while the app is running.
    pub(crate) fn retry_preview_save(&self, prefs: &mut ClientPrefsData) -> std::io::Result<()> {
        if !self.preview_save_pending() {
            return Ok(());
        }
        self.update(prefs, |next| next.skip_last_picture = true)?;
        self.clear_preview_marker()
    }

    pub(crate) fn clear_preview_marker(&self) -> std::io::Result<()> {
        match fs::remove_file(self.opt_out_file()) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
        self.preview_opt_out.store(false, SeqCst);
        Ok(())
    }

    pub(crate) fn previews_blocked(&self) -> bool {
        self.read_failed.load(SeqCst) || self.preview_opt_out.load(SeqCst)
    }

    fn read_preferences(&self) -> std::io::Result<ClientPrefsData> {
        let mut prefs = self.read_or_recover()?;
        if self.preview_opt_out.load(SeqCst) || self.opt_out_file().try_exists()? {
            self.preview_opt_out.store(true, SeqCst);
            prefs.skip_last_picture = true;
        }
        Ok(prefs)
    }

    pub fn load(&self) -> ClientPrefsData {
        let result = self.read_preferences();
        self.read_failed.store(result.is_err(), SeqCst);
        result.unwrap_or_else(|error| {
            tracing::warn!(%error, "will retry reading client preferences before editing");
            ClientPrefsData::default()
        })
    }

    pub fn take_recovery_notice(&self) -> bool {
        self.recovered.swap(false, SeqCst)
    }

    /// Retry before applying the edit, so unrelated fields come from the real
    /// file, never from the temporary defaults shown while it was unavailable.
    pub fn retry_read(&self, prefs: &mut ClientPrefsData) -> std::io::Result<bool> {
        if !self.read_failed.load(SeqCst) {
            return Ok(false);
        }
        *prefs = self.read_preferences()?;
        self.read_failed.store(false, SeqCst);
        Ok(true)
    }

    pub fn save_language(&self, prefs: &mut ClientPrefsData, tag: &str) -> std::io::Result<()> {
        self.update(prefs, |next| next.language = tag.to_owned())
    }

    /// Publishes a change only after the atomic replacement succeeds.
    pub fn update(
        &self,
        prefs: &mut ClientPrefsData,
        change: impl FnOnce(&mut ClientPrefsData),
    ) -> std::io::Result<()> {
        self.retry_read(prefs)?;
        let mut next = prefs.clone();
        change(&mut next);
        self.save(&next)?;
        *prefs = next;
        Ok(())
    }

    pub fn save(&self, data: &ClientPrefsData) -> std::io::Result<()> {
        if self.read_failed.load(SeqCst) {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidData,
                "refusing to overwrite unreadable client preferences"));
        }
        self.write(data)
    }

    /// Removes the preferences of a device that was unpaired from the file. It
    /// stays removed until `forgotten` tells that memory has followed.
    pub(super) fn forget(&self, host_id: &str) -> std::io::Result<()> {
        let mut gone = self.gone.lock();
        gone.insert(host_id.to_owned());
        let bytes = match fs::read(&self.file_path) {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            read => read?,
        };
        self.replace(&serde_json::from_slice(&bytes)?, &gone)
    }

    pub fn forgotten(&self, host_id: &str) {
        self.gone.lock().remove(host_id);
    }

    fn write(&self, data: &ClientPrefsData) -> std::io::Result<()> {
        self.replace(data, &self.gone.lock())
    }

    /// Two writers must not undo what the other one did, so `gone` is locked.
    fn replace(&self, data: &ClientPrefsData, gone: &HashSet<String>) -> std::io::Result<()> {
        if let Some(parent) = self.file_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut kept = std::borrow::Cow::Borrowed(data);
        let left_out = |id: &&String| is_visit(id) || gone.contains(*id);
        let left_out: Vec<_> = data.hosts_with_choices().filter(left_out).cloned().collect();
        for id in &left_out {
            kept.to_mut().forget_host(id);
        }
        let json = serde_json::to_string_pretty(&*kept)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        use std::io::Write;
        let parent = self.file_path.parent().unwrap_or(Path::new("."));
        let mut file = tempfile::NamedTempFile::new_in(parent)?;
        file.write_all(json.as_bytes())?;
        file.as_file().sync_all()?;
        file.persist(&self.file_path).map_err(|e| e.error)?;
        Ok(())
    }
}

// MARK: - TLS Certificate SHA-256 Fingerprint Utilities

pub fn normalize_fingerprint(input: &str) -> String {
    let mut s = input.trim().to_ascii_lowercase();
    if let Some(rest) = s.strip_prefix("sha256:") {
        s = rest.to_string();
    } else if let Some(rest) = s.strip_prefix("sha256 ") {
        s = rest.to_string();
    }
    s.chars().filter(|c| c.is_ascii_hexdigit()).collect()
}

pub fn sha256_hex(der_bytes: &[u8]) -> String {
    let digest = Sha256::digest(der_bytes);
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

pub fn format_fingerprint_full(raw_hex: &str) -> String {
    let clean = normalize_fingerprint(raw_hex).to_ascii_uppercase();
    clean
        .as_bytes()
        .chunks(2)
        .filter_map(|chunk| std::str::from_utf8(chunk).ok())
        .collect::<Vec<_>>()
        .join(":")
}

/// Formats fingerprint as `SHA256 01:23:45:…:CD:EF` per UI design spec §6.
pub fn format_fingerprint_short(raw_hex: &str) -> String {
    let full = format_fingerprint_full(raw_hex);
    let pairs: Vec<&str> = full.split(':').collect();
    if pairs.len() <= 6 {
        return format!("SHA256 {full}");
    }
    format!(
        "SHA256 {}:{}:{}:\u{2026}:{}:{}",
        pairs[0],
        pairs[1],
        pairs[2],
        pairs[pairs.len() - 2],
        pairs[pairs.len() - 1]
    )
}

pub fn constant_time_fingerprint_eq(a: &str, b: &str) -> bool {
    let lhs = normalize_fingerprint(a);
    let rhs = normalize_fingerprint(b);
    if lhs.is_empty() || lhs.len() != rhs.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in lhs.bytes().zip(rhs.bytes()) {
        diff |= x ^ y;
    }
    diff == 0
}

#[test]
fn a_temporary_visit_is_never_written() {
    let dir = tempfile::tempdir().unwrap();
    let id = format!("{VISIT}key");
    let host = PairedHostRecord {
        host_id: id.clone(),
        host_name: "Guest room".into(),
        address: "iroh:ticket".into(),
        port: 0,
        cert_fingerprint: "key".into(),
        auth_token: "secret".into(),
        clipboard_enabled: false,
        selected_display_id: None,
        client_id: None,
        wake_interfaces: Vec::new(),
        power_capable: None,
    };
    let pairs = PairingStore::new(dir.path().join("client_hosts.json"));
    assert!(pairs.upsert_host(host, &pairs.load()).is_err());

    let history = SessionHistoryStore::new(dir.path().join("client_sessions.json"));
    history.record(SessionHistoryEntry {
        host_id: id.clone(),
        host_name: "Guest room".into(),
        started_at_unix: 1,
        duration_secs: 60,
        mode_label: "control".into(),
    });
    assert!(history.load().is_empty());

    let prefs = ClientPrefsStore::new(dir.path().join("client_prefs.json"));
    let mut data = ClientPrefsData::default();
    data.initialize_profiles(&[], Default::default());
    data.host_profiles.insert(id.clone(), DevicePreferences::default());
    data.host_profiles.insert("paired".into(), DevicePreferences::default());
    data.video_limits_mbps.insert(id.clone(), 20);
    data.video_start_mbps.insert(id.clone(), 20);
    data.frame_rate_caps.insert(id.clone(), Default::default());
    prefs.save(&data).unwrap();
    assert!(data.host_profiles.contains_key(&id), "the open visit keeps its choices");
    let saved = prefs.load();
    assert!(saved.host_profiles.contains_key("paired"));
    assert_eq!(saved.hosts_with_choices().count(), 1);
    for file in fs::read_dir(dir.path()).unwrap() {
        let text = fs::read_to_string(file.unwrap().path()).unwrap();
        assert!(!text.contains(VISIT) && !text.contains("Guest room") && !text.contains("secret"));
    }
}

#[test]
fn pending_preview_opt_out_recovers_even_when_neither_file_was_writable() {
    let root = tempfile::tempdir().unwrap();
    let parent = root.path().join("profile");
    let file = parent.join("prefs.json");
    let store = ClientPrefsStore::new(file.clone());
    let mut prefs = ClientPrefsData { language: "en".into(), ..Default::default() };
    store.save(&prefs).unwrap();
    let backup = root.path().join("unavailable");
    fs::rename(&parent, &backup).unwrap();
    fs::write(&parent, "blocked").unwrap();
    assert!(store.update(&mut prefs, |p| p.skip_last_picture = true).is_err());
    store.defer_preview_opt_out();
    assert!(!store.opt_out_file().exists());
    assert!(store.retry_preview_save(&mut prefs).is_err());
    assert!(store.preview_save_pending() && store.previews_blocked());
    fs::remove_file(&parent).unwrap();
    fs::rename(backup, parent).unwrap();
    store.retry_preview_save(&mut prefs).unwrap();
    assert!(prefs.skip_last_picture && !store.preview_save_pending());
    let restarted = ClientPrefsStore::new(file).load();
    assert!(restarted.skip_last_picture);
    assert_eq!(restarted.language, "en");
}

#[test]
fn unreadable_preferences_and_failed_opt_out_survive_read_retry_and_restart() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("prefs.json");
    let store = ClientPrefsStore::new(file.clone());
    fs::create_dir(&file).unwrap();
    let mut prefs = store.load();
    assert!(store.previews_blocked());
    assert!(store.retry_read(&mut prefs).is_err());
    store.defer_preview_opt_out();
    fs::remove_dir(&file).unwrap();
    fs::write(&file, serde_json::to_vec(&ClientPrefsData::default()).unwrap()).unwrap();
    assert!(store.retry_read(&mut prefs).unwrap());
    assert!(prefs.skip_last_picture && store.previews_blocked());
    let reopened = ClientPrefsStore::new(file.clone());
    let mut prefs = reopened.load();
    assert!(prefs.skip_last_picture && reopened.previews_blocked());
    reopened.update(&mut prefs, |p| p.skip_last_picture = false).unwrap();
    reopened.clear_preview_marker().unwrap();
    assert!(!reopened.previews_blocked() && !reopened.load().skip_last_picture);
    fs::write(&file, "{").unwrap();
    assert!(reopened.load().skip_last_picture);
    assert!(ClientPrefsStore::new(file).load().skip_last_picture);
}
