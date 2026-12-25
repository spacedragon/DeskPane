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

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PairedClient {
    pub client_id: String,
    pub client_name: String,
    pub auth_token: String,
    pub clipboard_enabled: bool,
    /// Granted on the Host, per device. Pairing alone does not include it, so
    /// records written before terminals existed load as not granted.
    #[serde(default)]
    pub terminal_enabled: bool,
    /// Granted on the Host, per device. Pairing alone does not include it.
    #[serde(default)]
    pub file_transfer_enabled: bool,
    #[serde(default)]
    pub gamepad_enabled: bool,
    /// Counts withdrawals, so that one followed by a new grant is still seen
    /// by a running Host and ends the session that had the old one.
    #[serde(default)]
    pub gamepad_revision: u64,
    /// Linux only. Pairing alone never includes the desktop there.
    #[serde(default)]
    pub desktop_share: DesktopShare,
    pub paired_at_unix: u64,
}

/// What a device may do with the desktop of a Linux Host. It belongs to the
/// pairing, so pairing again starts without it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DesktopShare {
    pub view: bool,
    /// Never set without `view`.
    pub input: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HostState {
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
}

impl Default for HostState {
    fn default() -> Self {
        let host_name = std::env::var("COMPUTERNAME")
            .or_else(|_| std::env::var("HOSTNAME"))
            .unwrap_or_else(|_| "DeskPane-Host".to_string());
        Self {
            clipboard_blocked: false,
            clipboard_revision: 0,
            #[cfg(target_os = "linux")]
            device_clipboard_revisions: Default::default(),
            host_id: Uuid::new_v4().to_string(),
            host_name,
            selected_display_id: None,
            control_enabled: true,
            paired_clients: Vec::new(),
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

/// Earlier versions created their directory with the umask of the user, which on
/// some systems lets the group write to it. Takes that away again, but only from
/// `.deskpane` in the home directory and `Host` below it. Any other place was
/// chosen by the user. Neither may be a link or belong to somebody else.
#[cfg(unix)]
fn tighten(dir: &Path, home: &Path) {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
    let own = home.join(".deskpane");
    let earlier = own.join("Host");
    let owned: &[&Path] = if dir == own {
        &[&own]
    } else if dir == earlier {
        &[&own, &earlier]
    } else {
        return;
    };
    for path in owned {
        let result = File::options()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(path)
            .and_then(|dir| {
                let meta = dir.metadata()?;
                if meta.uid() != unsafe { libc::geteuid() } || meta.mode() & 0o022 == 0 {
                    return Ok(());
                }
                dir.set_permissions(fs::Permissions::from_mode(0o700))
            });
        if let Err(e) = result {
            tracing::warn!("cannot restrict {}: {e}", path.display());
            // Below a link everything is a place the user chose.
            return;
        }
    }
}

#[derive(Debug, Clone)]
pub struct HostStore {
    dir: PathBuf,
    #[cfg(test)]
    fail_write: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl HostStore {
    pub fn new(dir: impl Into<PathBuf>) -> Result<Self, ConfigError> {
        let dir = dir.into();
        deskpane_iroh::private_dir(&dir)?;
        #[cfg(unix)]
        if let Some(home) = std::env::var_os("HOME") {
            tighten(&dir, Path::new(&home));
        }
        Ok(Self {
            dir,
            #[cfg(test)]
            fail_write: Default::default(),
        })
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
        if !self.state_path().exists() {
            let state = HostState::default();
            self.write_state(&state)?;
            return Ok(state);
        }
        self.read_state()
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
        let _lock = self.lock_state()?;
        let mut state = self.read_state()?;
        let result = change(&mut state);
        if result.is_some() {
            self.write_state(&state)?;
        }
        Ok((state, result))
    }

    /// When any process last saved the state.
    pub(crate) fn modified(&self) -> Option<std::time::SystemTime> {
        fs::metadata(self.state_path()).ok()?.modified().ok()
    }

    /// The devices paired with the identity in `dir`. Creates nothing. A state
    /// that cannot be read is an error, never a reason to start over.
    pub(crate) fn pairings(dir: &Path) -> Result<Vec<PairedClient>, ConfigError> {
        let store = Self {
            dir: dir.into(),
            #[cfg(test)]
            fail_write: Default::default(),
        };
        match store.read_state() {
            Ok(state) => Ok(state.paired_clients),
            Err(ConfigError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(e) => Err(e),
        }
    }

    /// Never creates the state, unlike `load_state`.
    #[cfg(target_os = "linux")]
    pub(crate) fn read_current(&self) -> Result<HostState, ConfigError> {
        let _lock = self.lock_state()?;
        self.read_state()
    }

    pub(crate) fn read_state(&self) -> Result<HostState, ConfigError> {
        Ok(serde_json::from_str(&fs::read_to_string(
            self.state_path(),
        )?)?)
    }

    fn write_state(&self, state: &HostState) -> Result<(), ConfigError> {
        #[cfg(test)]
        if self.fail_write.swap(false, std::sync::atomic::Ordering::Relaxed) {
            return Err(std::io::Error::other("injected state write failure").into());
        }
        let json = serde_json::to_string_pretty(state)?;
        let mut tmp = tempfile::NamedTempFile::new_in(&self.dir)?;
        std::io::Write::write_all(&mut tmp, json.as_bytes())?;
        tmp.as_file().sync_all()?;
        tmp.persist(self.state_path()).map_err(|e| e.error)?;
        Ok(())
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
    fn earlier_pairings_load_without_the_desktop_and_are_never_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("host_state.json");
        assert!(HostStore::pairings(dir.path()).unwrap().is_empty());
        assert!(!path.exists());
        let mut state = serde_json::to_value(HostState::default()).unwrap();
        fs::write(&path, state.to_string()).unwrap();
        assert!(HostStore::pairings(dir.path()).unwrap().is_empty());
        state["paired_clients"] = serde_json::json!([{
            "client_id": "iroh:a",
            "client_name": "fixture",
            "auth_token": "test",
            "clipboard_enabled": false,
            "paired_at_unix": 1,
        }]);
        fs::write(&path, state.to_string()).unwrap();
        assert!(!HostStore::pairings(dir.path()).unwrap().is_empty());
        let store = HostStore::new(dir.path()).unwrap();
        let saved = store.load_state().unwrap().paired_clients;
        assert_eq!(saved[0].desktop_share, DesktopShare::default());
        fs::write(&path, "{").unwrap();
        assert!(HostStore::pairings(dir.path()).is_err());
    }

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
}
