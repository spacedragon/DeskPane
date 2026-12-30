use std::collections::VecDeque;
use std::net::{IpAddr, SocketAddr};
use std::time::{Duration, Instant};

use rand::Rng;
use tokio::sync::oneshot;

pub const CODE_TTL: Duration = Duration::from_secs(300);

/// The OS can assign different UDP ports to the two address families.
#[derive(Clone, Copy)]
pub(crate) struct CodeEndpoint {
    pub id: deskpane_iroh::EndpointId,
    ipv4: Option<u16>,
    ipv6: Option<u16>,
}

impl CodeEndpoint {
    pub fn from_sockets(id: deskpane_iroh::EndpointId, sockets: &[SocketAddr]) -> Option<Self> {
        let ipv4 = sockets.iter().find(|a| a.is_ipv4()).map(SocketAddr::port);
        let ipv6 = sockets.iter().find(|a| a.is_ipv6()).map(SocketAddr::port);
        (ipv4.is_some() || ipv6.is_some()).then_some(Self { id, ipv4, ipv6 })
    }

    pub fn location(self, peer: IpAddr) -> Option<(deskpane_iroh::EndpointId, u16)> {
        let port = match peer {
            IpAddr::V4(_) => self.ipv4,
            IpAddr::V6(_) => self.ipv6,
        }?;
        Some((self.id, port))
    }
}

/// Shared by TLS and iroh. Only a local action opens a window. Neither
/// regeneration nor changing peer identities resets the failure budget.
#[derive(Default)]
pub(crate) struct PairingCodes {
    pub host: deskpane_host_core::Host,
    #[cfg(feature = "browser-tests")]
    pub drop_exchange: Option<&'static str>,
    pub checks: Vec<deskpane_host_core::DiskCheck>,
    pub checking: std::collections::HashSet<[u8; 32]>,
    pub locates: std::collections::HashMap<std::net::IpAddr, VecDeque<Instant>>,
    pub endpoint: Option<CodeEndpoint>,
    pub before_save: std::collections::HashMap<[u8; 32], crate::config::PairedClient>,
    /// The client ID behind the key of every device that has paired over TLS
    /// since the start. That key is only a hash. A check of the disk needs the
    /// ID, however many pairings of the device have been saved meanwhile.
    pub tls_ids: std::collections::HashMap<[u8; 32], String>,
    pub writer_epoch: u64,
    pub writing: Option<[u8; 32]>,
    /// Instead of `tcp_in_lan`.
    #[cfg(test)]
    pub scan: Option<fn(std::net::SocketAddr, std::net::SocketAddr) -> bool>,
    #[cfg(test)]
    pub tracked: usize,
    #[cfg(test)]
    pub before_input: Option<Box<dyn FnOnce() + Send>>,
    #[cfg(test)]
    pub cleanup: Option<oneshot::Receiver<()>>,
    pub reservation: Option<deskpane_host_core::Id>,
    pub revoked_desktop: Option<deskpane_host_core::Id>,
    pub live: Option<(
        deskpane_host_core::Id,
        tokio::sync::watch::Sender<()>,
        String,
    )>,
    pub guests: std::collections::HashSet<[u8; 32]>,
    pub number: Option<deskpane_code::Number>,
    pub number_stale: bool,
    pub number_fetching: bool,
    pub waiting_for_relay: bool,
    pub number_failed: bool,
    pub directory: crate::directory::DirectoryAccess,
    pub change: crate::local::NumberChange,
    pub change_at: Option<Instant>,
    pub created: bool,
    pub session_key_guest: bool,
    pub cleanup_started: Option<Instant>,
    pub long_term: bool,
    pub offer_generation: u64,
    pub offer_audio: bool,
    pub removal_failed: Option<deskpane_host_core::Id>,
    #[cfg(test)]
    pub fail_rollback: bool,
    pub current: Option<deskpane_host_core::Id>,
    pub removing: Vec<(deskpane_host_core::Id, String)>,
}

impl PairingCodes {
    pub fn withdrawing(&self) -> bool {
        self.current.is_some_and(|id| self.host.revoking(id)
            || self.removing.iter().any(|(code, _)| *code == id))
    }

    pub fn pairing_blocker(&self) -> Option<&'static str> {
        if self.restart_required() {
            Some("deskpane:desktop_cleanup_stalled")
        } else if self.cleanup_started.is_some() || self.host.cleaning() {
            Some("deskpane:desktop_cleaning")
        } else if self.session_key_guest || self.host.guest_open() {
            Some("deskpane:pair_guest_active")
        } else {
            None
        }
    }

    pub fn restart_required(&self) -> bool {
        self.cleanup_started.is_some_and(|at| at.elapsed() >= Duration::from_secs(15))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decision {
    Allow(deskpane_iroh::approval::VerifiedPath),
    RouteChanged,
    Deny,
    Expired,
    Unavailable,
    Busy,
    Cancelled,
}

impl Decision {
    pub fn reason(self) -> Option<&'static str> {
        Some(match self {
            Self::Allow(_) => return None,
            Self::RouteChanged => deskpane_iroh::approval::ROUTE_CHANGED,
            Self::Deny => "pairing_rejected_by_host",
            Self::Expired => "pairing_approval_timeout",
            Self::Unavailable => "pairing_approval_unavailable",
            Self::Busy => "pairing_busy",
            Self::Cancelled => "pairing_cancelled",
        })
    }
}

pub struct PendingPairingApproval {
    pub(crate) verify: Box<dyn FnOnce() -> Option<deskpane_iroh::approval::VerifiedPath> + Send>,
    pub comparison: String,
    pub client_id: String,
    pub client_name: String,
    pub responder: oneshot::Sender<Decision>,
}

pub fn generate_auth_token() -> String {
    let mut rng = rand::thread_rng();
    let bytes: [u8; 32] = rng.gen();
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    format!("dpk_{hex}")
}

pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// A cancelled writer can be noticed by any operation that calls tick.
/// Drain the notifications before the next operation can enter this lock.
pub(crate) struct CodeGuard<'a>(std::sync::MutexGuard<'a, PairingCodes>);

impl std::ops::Deref for CodeGuard<'_> {
    type Target = PairingCodes;
    fn deref(&self) -> &PairingCodes {
        &self.0
    }
}
impl std::ops::DerefMut for CodeGuard<'_> {
    fn deref_mut(&mut self) -> &mut PairingCodes {
        &mut self.0
    }
}
impl Drop for CodeGuard<'_> {
    fn drop(&mut self) {
        self.0.drain_checks();
    }
}
impl PairingCodes {
    fn drain_checks(&mut self) {
        while let Some(check) = self.host.take_disk_check() {
            self.stop(check.stop);
            self.checking.insert(check.key);
            self.checks.push(check);
        }
    }
}
impl crate::session::HostRuntime {
    pub(crate) fn codes(&self) -> CodeGuard<'_> {
        let mut codes = CodeGuard(self.pairing_codes.lock().unwrap());
        codes.drain_checks();
        codes
    }
}
