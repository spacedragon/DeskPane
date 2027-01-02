use std::fs::{self, File, TryLockError};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rcgen::{CertificateParams, DnType, KeyPair, SanType};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;
use uuid::Uuid;

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("certificate error: {0}")]
    Cert(String),
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PairedClient {
    #[serde(default)]
    pub kind: deskpane_protocol::code::Kind,
    pub client_id: String,
    pub client_name: String,
    pub auth_token: String,
    pub clipboard_enabled: bool,
    /// The following three come with the pairing. Hosts before
    /// `HostState::pairing_is_trust` granted each one per device. No switch
    /// changes them any more. Tests do, to act as such a Host.
    #[serde(default)]
    pub terminal_enabled: bool,
    #[serde(default)]
    pub file_transfer_enabled: bool,
    #[serde(default)]
    pub gamepad_enabled: bool,
    /// Counts withdrawals, so that one followed by a new grant is still seen
    /// by a running Host and ends the session that had the old one.
    #[serde(default)]
    pub gamepad_revision: u64,
    pub paired_at_unix: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HostState {
    /// Every paired app may use everything this Host offers. Missing in
    /// files of earlier versions, whose switches `read_state` then ignores.
    /// Those versions drop it when they save, so it is never out of date.
    #[serde(default)]
    pub pairing_is_trust: bool,
    /// For every device. No switch sets it any more, see `PairedClient`.
    #[serde(default)]
    pub clipboard_blocked: bool,
    /// Count withdrawals even if another Host process sees only the reopen.
    #[serde(default)]
    pub clipboard_revision: u64,
    /// Linux device withdrawals since pairing. Old state files start at zero.
    #[cfg(target_os = "linux")]
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub device_clipboard_revisions: std::collections::BTreeMap<String, u64>,
    pub host_id: String,
    pub host_name: String,
    pub selected_display_id: Option<String>,
    pub control_enabled: bool,
    pub paired_clients: Vec<PairedClient>,
    /// Whoever redeemed a session key. Never saved, see `temporary.rs`.
    #[serde(skip)]
    pub temporary: Vec<PairedClient>,
}

// Earlier Hosts grant app rights to all entries in paired_clients when
// migrating an old file. Never expose a browser credential in that array.
// A rollback can drop browser pairings on save, but cannot upgrade one.
#[derive(Serialize, Deserialize)]
struct StoredState {
    #[serde(flatten)]
    state: HostState,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    paired_browsers: Vec<PairedClient>,
}

/// What earlier versions called a computer whose name they did not find, which
/// was every Linux desktop.
pub const UNNAMED: &str = "DeskPane-Host";

pub fn computer_name() -> String {
    let var = |name| std::env::var(name).ok();
    let name = var("COMPUTERNAME").or_else(|| var("HOSTNAME"));
    // Desktops do not export it.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let name = name.or_else(|| {
        let mut name = [0; 256];
        let failed = unsafe { libc::gethostname(name.as_mut_ptr().cast(), name.len() - 1) } != 0;
        let end = name.iter().position(|&b| b == 0)?;
        (!failed).then(|| String::from_utf8_lossy(&name[..end]).into_owned())
    });
    name.filter(|name| !name.trim().is_empty())
        .unwrap_or_else(|| UNNAMED.into())
}

impl HostState {
    /// Turns the permissions of earlier versions into plain pairings. The
    /// main switch stays as the user left it, and each client keeps its own
    /// choice about the clipboard.
    fn trust_pairings(&mut self) {
        for client in &mut self.paired_clients {
            if client.kind == deskpane_protocol::code::Kind::Browser {
                client.clipboard_enabled = false;
                client.terminal_enabled = false;
                client.file_transfer_enabled = false;
                client.gamepad_enabled = false;
            }
        }
        if std::mem::replace(&mut self.pairing_is_trust, true) {
            return;
        }
        self.clipboard_blocked = false;
        for client in &mut self.paired_clients {
            if client.kind == deskpane_protocol::code::Kind::Browser { continue; }
            client.terminal_enabled = true;
            client.file_transfer_enabled = true;
            client.gamepad_enabled = true;
        }
    }
}

impl Default for HostState {
    fn default() -> Self {
        Self {
            pairing_is_trust: true,
            clipboard_blocked: false,
            clipboard_revision: 0,
            #[cfg(target_os = "linux")]
            device_clipboard_revisions: Default::default(),
            host_id: Uuid::new_v4().to_string(),
            host_name: computer_name(),
            selected_display_id: None,
            control_enabled: true,
            paired_clients: Vec::new(),
            temporary: Vec::new(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct TlsIdentity {
    pub cert_pem: String,
    pub key_pem: String,
    pub cert_der: Vec<u8>,
    /// Lowercase 64-character hex SHA-256 fingerprint of leaf certificate DER bytes.
    pub fingerprint_sha256: String,
}

impl TlsIdentity {
    pub fn formatted_fingerprint(&self) -> String {
        self.fingerprint_sha256
            .as_bytes()
            .chunks(2)
            .map(|c| std::str::from_utf8(c).unwrap_or("").to_uppercase())
            .collect::<Vec<_>>()
            .join(":")
    }
}

/// An exclusive advisory lock. Closing the file is not enough to release it: a
/// child process being started shares the open file until it has called exec.
#[derive(Debug)]
pub(crate) struct FileLock(File);

impl FileLock {
    pub(crate) fn try_new(file: File) -> Result<Self, TryLockError> {
        file.try_lock()?;
        Ok(Self(file))
    }
}

impl Drop for FileLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

impl std::ops::Deref for FileLock {
    type Target = File;
    fn deref(&self) -> &File {
        &self.0
    }
}

/// Only for the state file, see `remove_leftovers`.
const TEMP_PREFIX: &str = ".host_state.";
const TEMP_SUFFIX: &str = ".tmp";

/// A flushed state that nobody can see yet. Dropping it leaves the saved state
/// as it was. The lock comes last, so that it also covers removing the file.
pub(crate) struct Staged<T> {
    file: tempfile::NamedTempFile,
    path: PathBuf,
    result: T,
    _lock: FileLock,
}

impl<T> Staged<T> {
    pub(crate) fn commit(self) -> Result<T, ConfigError> {
        self.file.persist(&self.path).map_err(|e| e.error)?;
        Ok(self.result)
    }
}

#[cfg(test)]
type SaveBarrier = tokio::sync::oneshot::Sender<std::sync::mpsc::Sender<()>>;

#[derive(Debug, Clone)]
pub struct HostStore {
    dir: PathBuf,
    #[cfg(test)]
    stall: std::sync::Arc<std::sync::Mutex<Option<SaveBarrier>>>,
    #[cfg(test)]
    fail_write: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl HostStore {
    pub fn new(dir: impl Into<PathBuf>) -> Result<Self, ConfigError> {
        let dir = dir.into();
        fs::create_dir_all(&dir)?;
        Ok(Self {
            dir,
            #[cfg(test)]
            stall: Default::default(),
            #[cfg(test)]
            fail_write: Default::default(),
        })
    }

    /// Inspect the saved state without creating a profile or a new identity.
    /// In an existing directory even the absence check takes the state lock.
    pub(crate) fn read_if_present(
        dir: impl Into<PathBuf>,
    ) -> Result<Option<HostState>, ConfigError> {
        let store = Self {
            dir: dir.into(),
            #[cfg(test)]
            stall: Default::default(),
            #[cfg(test)]
            fail_write: Default::default(),
        };
        if !store.dir.try_exists()? {
            return Ok(None);
        }
        let _lock = store.lock_state()?;
        store.read_optional()
    }

    /// Caller holds the state lock. Never replace unreadable settings with defaults.
    fn read_optional(&self) -> Result<Option<HostState>, ConfigError> {
        match self.read_state() {
            Ok(state) => Ok(Some(state)),
            Err(ConfigError::Io(err)) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err),
        }
    }

    /// Whether the user turned off the Host kept in `dir`. A missing file is a
    /// fresh installation and starts on; read or parse errors are returned so
    /// the caller can report them instead of starting anyway.
    pub fn turned_off(dir: impl Into<PathBuf>) -> Result<bool, ConfigError> {
        Ok(Self::read_if_present(dir)?.is_some_and(|state| !state.control_enabled))
    }

    #[cfg(test)]
    pub(crate) fn fail_next_write(&self) {
        self.fail_write.store(true, std::sync::atomic::Ordering::Relaxed);
    }

    pub fn default_state_dir() -> PathBuf {
        if let Ok(custom) = std::env::var("DESKPANE_STATE_DIR") {
            return PathBuf::from(custom);
        }
        if let Ok(appdata) = std::env::var("APPDATA") {
            return PathBuf::from(appdata).join("DeskPane");
        }
        if let Ok(home) = std::env::var("HOME") {
            return PathBuf::from(home).join(".deskpane");
        }
        PathBuf::from(".deskpane")
    }

    pub(crate) fn scene_path(&self) -> PathBuf {
        self.dir.join("scene_preferences.json")
    }

    fn state_path(&self) -> PathBuf {
        self.dir.join("host_state.json")
    }

    fn cert_path(&self) -> PathBuf {
        self.dir.join("host_cert.pem")
    }

    fn key_path(&self) -> PathBuf {
        self.dir.join("host_key.pem")
    }

    /// Excludes other processes while the state is read or replaced. The state
    /// file itself is replaced on every save, so the lock has its own file.
    /// Holders only do a few small file operations.
    fn lock_state(&self) -> Result<FileLock, ConfigError> {
        let mut options = File::options();
        options.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let path = self.dir.join("host_state.lock");
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            match FileLock::try_new(options.open(&path)?) {
                Ok(lock) => return Ok(lock),
                Err(TryLockError::WouldBlock) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(e) => return Err(std::io::Error::from(e).into()),
            }
        }
    }

    /// Creates the state on first use.
    pub fn load_state(&self) -> Result<HostState, ConfigError> {
        let _lock = self.lock_state()?;
        self.remove_leftovers();
        if let Some(state) = self.read_optional()? {
            return Ok(state);
        }
        let state = HostState::default();
        self.write_state(&state)?;
        Ok(state)
    }

    /// A process killed while saving leaves its temporary file. The caller holds
    /// the state lock, so nobody is writing one now. Other components and earlier
    /// versions use other names, and theirs are left alone.
    fn remove_leftovers(&self) {
        for entry in fs::read_dir(&self.dir).into_iter().flatten().flatten() {
            let name = entry.file_name();
            let ours = name.to_str()
                .and_then(|n| n.strip_prefix(TEMP_PREFIX)?.strip_suffix(TEMP_SUFFIX))
                .is_some_and(|n| n.len() == 6 && n.bytes().all(|b| b.is_ascii_alphanumeric()));
            // Does not follow links.
            if ours && entry.file_type().is_ok_and(|t| t.is_file()) {
                if let Err(e) = fs::remove_file(entry.path()) {
                    tracing::warn!("cannot remove an unfinished save: {e}");
                }
            }
        }
    }

    /// Save an explicit off choice even if the listener has not started yet.
    pub fn turn_off_offline(&self) -> Result<(), ConfigError> {
        let _lock = self.lock_state()?;
        let mut state = self.read_optional()?.unwrap_or_default();
        state.control_enabled = false;
        self.write_state(&state)
    }

    /// Replaces the whole state. A running Host must go through
    /// `HostRuntime::change_state` instead, or it would undo the changes of
    /// other processes.
    pub fn save_state(&self, state: &HostState) -> Result<(), ConfigError> {
        let _lock = self.lock_state()?;
        self.write_state(state)
    }

    /// Reads the latest state, changes it and saves it under one lock. `None`
    /// saves nothing. A missing file is an error here: creating a new identity
    /// under a running Host would hide the loss.
    pub(crate) fn update_state<T>(
        &self,
        change: impl FnOnce(&mut HostState) -> Option<T>,
    ) -> Result<(HostState, Option<T>), ConfigError> {
        self.update_if(change, || true)
    }

    pub(crate) fn update_if<T>(
        &self,
        change: impl FnOnce(&mut HostState) -> Option<T>,
        current: impl Fn() -> bool,
    ) -> Result<(HostState, Option<T>), ConfigError> {
        let (state, staged) = self.stage_if(change, current)?;
        Ok((state, staged.map(Staged::commit).transpose()?))
    }

    /// `update_if` up to the final rename. Until `Staged::commit` the file is
    /// unchanged, and other processes wait for the lock.
    pub(crate) fn stage_if<T>(
        &self,
        change: impl FnOnce(&mut HostState) -> Option<T>,
        current: impl Fn() -> bool,
    ) -> Result<(HostState, Option<Staged<T>>), ConfigError> {
        let lock = self.lock_state()?;
        let mut state = self.read_state()?;
        if !current() {
            return Ok((state, None));
        }
        let Some(result) = change(&mut state) else {
            return Ok((state, None));
        };
        let file = self.flush(&state)?;
        // A withdrawal or a cancelled request can arrive during the flush.
        if !current() {
            return Ok((self.read_state()?, None));
        }
        Ok((state, Some(Staged { file, path: self.state_path(), result, _lock: lock })))
    }

    /// When any process last saved the state.
    pub(crate) fn modified(&self) -> Option<std::time::SystemTime> {
        fs::metadata(self.state_path()).ok()?.modified().ok()
    }

    /// Read-only inspection of the old CLI directory, which may not be ours.
    #[cfg(target_os = "linux")]
    pub(crate) fn inspect(dir: impl Into<PathBuf>) -> Result<Option<HostState>, ConfigError> {
        Self {
            dir: dir.into(),
            #[cfg(test)]
            stall: Default::default(),
            #[cfg(test)]
            fail_write: Default::default(),
        }
        .read_optional()
    }

    /// Never creates the state, unlike `load_state`.
    pub(crate) fn read_current(&self) -> Result<HostState, ConfigError> {
        let _lock = self.lock_state()?;
        self.read_state()
    }

    pub(crate) fn read_state(&self) -> Result<HostState, ConfigError> {
        let StoredState { mut state, paired_browsers } =
            serde_json::from_str(&fs::read_to_string(self.state_path())?)?;
        state.paired_clients.extend(paired_browsers.into_iter().map(|mut c| {
            c.kind = deskpane_protocol::code::Kind::Browser;
            c
        }));
        state.trust_pairings();
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if state.host_name == UNNAMED {
            state.host_name = computer_name();
        }
        Ok(state)
    }

    #[cfg(test)]
    pub(crate) fn stall_next_save(&self) -> tokio::sync::oneshot::Receiver<std::sync::mpsc::Sender<()>> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        *self.stall.lock().unwrap() = Some(tx);
        rx
    }

    fn write_state(&self, state: &HostState) -> Result<(), ConfigError> {
        self.flush(state)?.persist(self.state_path()).map_err(|e| e.error)?;
        Ok(())
    }

    fn flush(&self, state: &HostState) -> Result<tempfile::NamedTempFile, ConfigError> {
        #[cfg(test)]
        if self.fail_write.swap(false, std::sync::atomic::Ordering::Relaxed) {
            return Err(std::io::Error::other("injected state write failure").into());
        }
        let mut state = state.clone();
        let paired_browsers = state.paired_clients.extract_if(.., |c|
            c.kind == deskpane_protocol::code::Kind::Browser
        ).collect();
        let json = serde_json::to_string_pretty(&StoredState { state, paired_browsers })?;
        let mut tmp = tempfile::Builder::new()
            .prefix(TEMP_PREFIX).suffix(TEMP_SUFFIX).rand_bytes(6)
            .tempfile_in(&self.dir)?;
        std::io::Write::write_all(&mut tmp, json.as_bytes())?;
        #[cfg(test)]
        let stall = self.stall.lock().unwrap().take();
        #[cfg(test)]
        if let Some(started) = stall {
            let (resume, wait) = std::sync::mpsc::channel();
            let _ = started.send(resume);
            let _ = wait.recv_timeout(Duration::from_secs(15));
            if self.fail_write.swap(false, std::sync::atomic::Ordering::Relaxed) {
                return Err(std::io::Error::other("injected flush failure").into());
            }
        }
        tmp.as_file().sync_all()?;
        Ok(tmp)
    }

    pub fn load_or_generate_tls(&self, host_name: &str) -> Result<TlsIdentity, ConfigError> {
        let cert_path = self.cert_path();
        let key_path = self.key_path();
        if cert_path.exists() && key_path.exists() {
            let cert_pem = fs::read_to_string(&cert_path)?;
            let key_pem = fs::read_to_string(&key_path)?;
            let cert_der = parse_single_cert_der(&cert_pem)?;
            let fingerprint_sha256 = sha256_hex(&cert_der);
            return Ok(TlsIdentity {
                cert_pem,
                key_pem,
                cert_der,
                fingerprint_sha256,
            });
        }

        let mut params = CertificateParams::new(vec![
            "localhost".to_string(),
            host_name.to_string(),
        ])
        .map_err(|e| ConfigError::Cert(e.to_string()))?;
        params
            .distinguished_name
            .push(DnType::CommonName, format!("DeskPane Host ({host_name})"));
        params
            .subject_alt_names
            .push(SanType::IpAddress(std::net::IpAddr::V4(
                std::net::Ipv4Addr::LOCALHOST,
            )));

        let key_pair = KeyPair::generate().map_err(|e| ConfigError::Cert(e.to_string()))?;
        let cert = params
            .self_signed(&key_pair)
            .map_err(|e| ConfigError::Cert(e.to_string()))?;

        let cert_pem = cert.pem();
        let key_pem = key_pair.serialize_pem();
        let cert_der = cert.der().to_vec();
        let fingerprint_sha256 = sha256_hex(&cert_der);

        fs::write(&cert_path, &cert_pem)?;
        fs::write(&key_path, &key_pem)?;

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&key_path, fs::Permissions::from_mode(0o600));
        }

        Ok(TlsIdentity {
            cert_pem,
            key_pem,
            cert_der,
            fingerprint_sha256,
        })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn parse_single_cert_der(pem: &str) -> Result<Vec<u8>, ConfigError> {
    let mut slice = pem.as_bytes();
    let certs: Vec<_> = rustls_pemfile::certs(&mut slice)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| ConfigError::Cert(e.to_string()))?;
    certs
        .into_iter()
        .next()
        .map(|c| c.to_vec())
        .ok_or_else(|| ConfigError::Cert("no certificate found in PEM".to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_released_lock_is_free_while_a_child_still_shares_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let store = HostStore::new(dir.path()).unwrap();
        let lock = store.lock_state().unwrap();
        // Shares the open file like a child between fork and exec.
        let _inherited = lock.try_clone().unwrap();
        let open = || File::open(dir.path().join("host_state.lock")).unwrap();
        assert!(FileLock::try_new(open()).is_err());
        drop(lock);
        assert!(FileLock::try_new(open()).is_ok());
    }
    #[test]
    fn starting_removes_only_its_own_unfinished_saves() {
        let dir = tempfile::tempdir().unwrap();
        let store = HostStore::new(dir.path()).unwrap();
        let state = store.load_state().unwrap();
        // What a process killed during a save leaves.
        let (_, left) = store.flush(&state).unwrap().keep().unwrap();
        assert!(left.exists());
        let others = [
            ".tmpAbC123", ".host_state.tmp", ".host_state.abc.tmp", ".host_state.a-c123.tmp",
            "x.host_state.AbC123.tmp", ".host_state.AbC123.tmp.bak", "host_state.json.tmp",
        ];
        for name in others {
            fs::write(dir.path().join(name), "someone else's").unwrap();
        }
        let folder = dir.path().join(".host_state.folder.tmp");
        fs::create_dir(&folder).unwrap();
        assert_eq!(store.load_state().unwrap().host_id, state.host_id);
        assert!(!left.exists() && folder.is_dir());
        for name in others {
            assert!(dir.path().join(name).exists(), "{name}");
        }
    }

    /// As 0.2.3 read and wrote it.
    #[derive(Serialize, Deserialize)]
    struct EarlierState {
        #[serde(default)]
        clipboard_blocked: bool,
        #[serde(default)]
        clipboard_revision: u64,
        host_id: String,
        host_name: String,
        selected_display_id: Option<String>,
        control_enabled: bool,
        paired_clients: Vec<PairedClient>,
    }

    fn earlier(control_enabled: bool) -> String {
        let client = |id: &str, enabled: bool| {
            serde_json::json!({
                "client_id": id, "client_name": id, "auth_token": format!("token-{id}"),
                "clipboard_enabled": enabled, "terminal_enabled": enabled,
                "gamepad_enabled": enabled, "gamepad_revision": 3, "paired_at_unix": 7,
            })
        };
        serde_json::json!({
            "clipboard_blocked": true, "clipboard_revision": 2, "host_id": "id", "host_name": "PC",
            "selected_display_id": null, "control_enabled": control_enabled,
            "paired_clients": [client("on", true), client("off", false)],
        })
        .to_string()
    }

    fn trusted(state: &HostState) -> bool {
        !state.clipboard_blocked
            && state
                .paired_clients
                .iter()
                .all(|c| c.terminal_enabled && c.file_transfer_enabled && c.gamepad_enabled)
    }

    #[test]
    fn earlier_permissions_become_plain_pairings_and_the_main_switch_stays() {
        for control_enabled in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let store = HostStore::new(dir.path()).unwrap();
            fs::write(store.state_path(), earlier(control_enabled)).unwrap();
            let state = store.load_state().unwrap();
            assert!(trusted(&state));
            assert_eq!(state.control_enabled, control_enabled);
            assert_eq!(HostStore::turned_off(dir.path()).unwrap(), !control_enabled);
            let clients: Vec<_> = state
                .paired_clients
                .iter()
                .map(|c| (c.auth_token.as_str(), c.clipboard_enabled, c.gamepad_revision))
                .collect();
            assert_eq!(clients, [("token-on", true, 3), ("token-off", false, 3)]);
            // Only once: a Host that withholds something later keeps doing so.
            let mut state = state.clone();
            state.paired_clients[0].terminal_enabled = false;
            store.save_state(&state).unwrap();
            assert!(!store.load_state().unwrap().paired_clients[0].terminal_enabled);
        }
        let dir = tempfile::tempdir().unwrap();
        let state = HostStore::new(dir.path()).unwrap().load_state().unwrap();
        assert!(state.pairing_is_trust && state.control_enabled);
        let missing = dir.path().join("missing");
        assert!(!HostStore::turned_off(&missing).unwrap() && !missing.exists());
    }

    #[test]
    fn default_start_propagates_parse_read_and_lock_errors() {
        let corrupt = tempfile::tempdir().unwrap();
        fs::write(corrupt.path().join("host_state.json"), "{not json").unwrap();
        assert!(matches!(
            HostStore::turned_off(corrupt.path()),
            Err(ConfigError::Json(_))
        ));
        for path in ["host_state.json", "host_state.lock"] {
            let dir = tempfile::tempdir().unwrap();
            fs::create_dir(dir.path().join(path)).unwrap();
            assert!(matches!(
                HostStore::turned_off(dir.path()),
                Err(ConfigError::Io(_))
            ));
        }
    }

    #[test]
    fn earlier_versions_keep_every_pairing_and_their_switches_end_with_them() {
        let dir = tempfile::tempdir().unwrap();
        let store = HostStore::new(dir.path()).unwrap();
        fs::write(store.state_path(), earlier(true)).unwrap();
        store.update_state(|_| Some(())).unwrap();
        // Back to an earlier version, where the user turns something off.
        let saved = fs::read_to_string(store.state_path()).unwrap();
        let mut old: EarlierState = serde_json::from_str(&saved).unwrap();
        assert_eq!(old.paired_clients.len(), 2);
        assert_eq!(old.paired_clients[1].auth_token, "token-off");
        assert!(old.control_enabled && old.clipboard_revision == 2);
        old.paired_clients[1].terminal_enabled = false;
        old.clipboard_blocked = true;
        fs::write(store.state_path(), serde_json::to_string(&old).unwrap()).unwrap();
        assert!(trusted(&store.load_state().unwrap()));
    }

    #[test]
    fn unnamed_host_name_is_replaced_with_computer_name_on_read() {
        let dir = tempfile::tempdir().unwrap();
        let store = HostStore::new(dir.path()).unwrap();
        let mut state = HostState {
            host_name: UNNAMED.into(),
            ..Default::default()
        };
        store.save_state(&state).unwrap();
        assert_eq!(store.load_state().unwrap().host_name, if cfg!(any(target_os = "linux", target_os = "macos")) { computer_name() } else { UNNAMED.into() });

        state.host_name = "Custom-Name".into();
        store.save_state(&state).unwrap();
        assert_eq!(store.load_state().unwrap().host_name, "Custom-Name");
    }
}
