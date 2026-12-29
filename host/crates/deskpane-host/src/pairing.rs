use std::collections::VecDeque;
use std::net::{IpAddr, SocketAddr};
use std::time::{Duration, Instant};

use rand::Rng;
use serde::{Deserialize, Serialize};
use tokio::sync::oneshot;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PairingInfo {
    pub host_id: String,
    pub host_name: String,
    pub listen_addr: String,
    pub cert_fingerprint: String,
    pub pairing_code: String,
    pub expires_in_secs: u64,
}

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
    pub legacy_status: Option<crate::local::OfferStatus>,
    pub created: bool,
    pub legacy_guest: bool,
    pub cleanup_started: Option<Instant>,
    pub long_term: bool,
    pub offer_generation: u64,
    pub offer_audio: bool,
    pub removal_failed: Option<deskpane_host_core::Id>,
    #[cfg(test)]
    pub fail_rollback: bool,
    pub current: Option<deskpane_host_core::Id>,
    pub removing: Vec<(deskpane_host_core::Id, String)>,
    pub active: Option<ActivePairingWindow>,
    last: Option<String>,
    failures: VecDeque<Instant>,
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
        } else if self.legacy_guest || self.host.guest_open() {
            Some("deskpane:pair_guest_active")
        } else {
            None
        }
    }

    pub fn restart_required(&self) -> bool {
        self.cleanup_started.is_some_and(|at| at.elapsed() >= Duration::from_secs(15))
    }

    fn prune_failures(&mut self, now: Instant) {
        self.failures
            .retain(|t| now.duration_since(*t) < Duration::from_secs(60));
    }

    pub fn retry_seconds(&self) -> u64 {
        if self.failures.len() < 10 {
            return 0;
        }
        let left = Duration::from_secs(60).saturating_sub(self.failures[0].elapsed());
        left.as_secs() + u64::from(left.subsec_nanos() > 0)
    }

    pub fn open(&mut self, code: Option<String>, ttl: Duration) -> Option<String> {
        if self.withdrawing() || self.pairing_blocker().is_some() {
            return None;
        }
        self.prune_failures(Instant::now());
        if self.failures.len() >= 10 {
            return None;
        }
        let window = match code {
            Some(code) => ActivePairingWindow::new(code, ttl),
            None => loop {
                let next = ActivePairingWindow::generate(ttl);
                if Some(&next.code) != self.last.as_ref() {
                    break next;
                }
            },
        };
        // Cancellation targets the new window. Keep established visits
        // and in-flight durable claims independent of its lifetime.
        self.host.replace_unused();
        self.current = None;
        self.long_term = false;
        self.offer_generation = rand::random();
        self.offer_audio = false;
        self.legacy_status = Some(crate::local::OfferStatus::Open);
        self.last = Some(window.code.clone());
        self.active = Some(window);
        self.last.clone()
    }

    pub fn redeem(&mut self, code: &str, full: bool) -> Result<(), &'static str> {
        const INVALID: &str = "pairing_code_invalid_or_expired";
        let Some(mut window) = self.active.take() else {
            return Err(INVALID);
        };
        if window.is_valid(code) {
            // Disclose capacity only after verification. Keep the original
            // deadline and remaining guesses while the Host frees a slot.
            if full {
                self.active = Some(window);
                return Err("pairing_device_limit");
            }
            self.legacy_status = Some(crate::local::OfferStatus::Used(String::new()));
            return Ok(());
        }
        if window.remaining_secs() == 0 {
            self.legacy_status = Some(crate::local::OfferStatus::Expired);
            return Err(INVALID);
        }
        {
            let now = Instant::now();
            self.prune_failures(now);
            self.failures.push_back(now);
            window.attempts_left -= 1;
            if window.attempts_left > 0 && self.failures.len() < 10 {
                self.active = Some(window);
            }
        }
        if self.active.is_none() {
            self.legacy_status = Some(crate::local::OfferStatus::Exhausted);
        }
        Err(INVALID)
    }
}

#[derive(Debug, Clone)]
pub struct ActivePairingWindow {
    pub code: String,
    pub expires_at: Instant,
    pub attempts_left: u8,
}

impl ActivePairingWindow {
    pub fn new(code: String, ttl: Duration) -> Self {
        Self {
            code,
            expires_at: Instant::now() + ttl.min(CODE_TTL),
            attempts_left: 5,
        }
    }

    pub fn generate(ttl: Duration) -> Self {
        let mut rng = rand::thread_rng();
        let code: u32 = rng.gen_range(100_000..=999_999);
        Self::new(code.to_string(), ttl)
    }

    pub fn is_valid(&self, candidate: &str) -> bool {
        candidate.len() == 6
            && candidate.bytes().all(|b| b.is_ascii_digit())
            && Instant::now() < self.expires_at
            && constant_time_eq(self.code.as_bytes(), candidate.as_bytes())
    }

    pub fn remaining_secs(&self) -> u64 {
        let left = self.expires_at.saturating_duration_since(Instant::now());
        left.as_secs() + u64::from(left.subsec_nanos() > 0)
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
    pub comparison: Option<String>,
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

#[test]
fn expired_digits_do_not_spend_the_attempt_budget() {
    let mut codes = PairingCodes::default();
    let digits = codes.open(None, Duration::ZERO).unwrap();
    assert!(codes.redeem(&digits, false).is_err());
    assert_eq!(codes.legacy_status, Some(crate::local::OfferStatus::Expired));
    assert!(codes.failures.is_empty());
}
