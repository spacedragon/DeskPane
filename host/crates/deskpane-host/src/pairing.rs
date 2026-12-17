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
            expires_at: Instant::now() + ttl,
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
            && Instant::now() <= self.expires_at
            && constant_time_eq(self.code.as_bytes(), candidate.as_bytes())
    }

    pub fn remaining_secs(&self) -> u64 {
        self.expires_at
            .saturating_duration_since(Instant::now())
            .as_secs()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decision {
    Allow,
    Deny,
    Expired,
    Unavailable,
    Busy,
    Cancelled,
}

impl Decision {
    pub fn reason(self) -> Option<&'static str> {
        Some(match self {
            Self::Allow => return None,
            Self::Deny => "pairing_rejected_by_host",
            Self::Expired => "pairing_approval_timeout",
            Self::Unavailable => "pairing_approval_unavailable",
            Self::Busy => "pairing_busy",
            Self::Cancelled => "pairing_cancelled",
        })
    }
}

pub struct PendingPairingApproval {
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
