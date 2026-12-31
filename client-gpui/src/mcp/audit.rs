//! Redacted audit log for all local MCP requests and control actions.
//!
//! Only timestamps, hashed/redacted caller and target identifiers, fixed action
//! names, outcomes, and short static reason codes are recorded. Terminal input,
//! terminal output, screenshot pixels, keystrokes, host addresses, and
//! credentials are never accepted or written here.

use std::collections::VecDeque;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::policy::now_unix_ms;

const MAX_IN_MEMORY_RECORDS: usize = 200;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuditOutcome {
    Allowed,
    Denied,
    Cancelled,
    Error,
    Unavailable,
    Control,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuditRecord {
    pub event_id: u64,
    pub timestamp_unix_ms: u64,
    /// Redacted caller identifier (e.g. `agent:a1b2c3d4e5f6` or `user:local`).
    pub caller_ref: String,
    /// Redacted Host identifier (e.g. `host:1234567890ab` or `none`).
    pub host_ref: String,
    /// Redacted session identifier (e.g. `session:abcdef123456` or `none`).
    pub session_ref: String,
    /// Fixed action name (e.g. `terminal_write`, `stop_all`).
    pub action: String,
    pub outcome: AuditOutcome,
    /// Fixed machine-readable reason code; never free-form terminal or error text.
    pub reason_code: String,
}

/// Computes a non-reversible redacted identifier for audit logs.
pub fn redact_identifier(prefix: &str, raw: Option<&str>) -> String {
    let Some(raw) = raw.map(str::trim).filter(|value| !value.is_empty()) else {
        return "none".to_string();
    };
    let digest = Sha256::digest(raw.as_bytes());
    let mut hex = String::with_capacity(12);
    for byte in &digest[..6] {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    format!("{prefix}:{hex}")
}

pub struct AuditLogger {
    file_path: Option<PathBuf>,
    next_id: AtomicU64,
    write_errors: AtomicU64,
    /// Serializes JSONL appends across concurrent request tasks so lines never
    /// interleave on disk.
    file_lock: Mutex<()>,
    recent: Mutex<VecDeque<AuditRecord>>,
}

impl AuditLogger {
    pub fn open(file_path: PathBuf) -> Self {
        Self {
            file_path: Some(file_path),
            next_id: AtomicU64::new(1),
            write_errors: AtomicU64::new(0),
            file_lock: Mutex::new(()),
            recent: Mutex::new(VecDeque::with_capacity(MAX_IN_MEMORY_RECORDS)),
        }
    }

    pub fn open_default() -> Self {
        Self::open(crate::platform::profile_dir().join("mcp_audit.jsonl"))
    }

    pub fn in_memory() -> Self {
        Self {
            file_path: None,
            next_id: AtomicU64::new(1),
            write_errors: AtomicU64::new(0),
            file_lock: Mutex::new(()),
            recent: Mutex::new(VecDeque::with_capacity(MAX_IN_MEMORY_RECORDS)),
        }
    }

    pub fn write_error_count(&self) -> u64 {
        self.write_errors.load(Ordering::SeqCst)
    }

    pub fn path(&self) -> Option<&Path> {
        self.file_path.as_deref()
    }

    pub fn record_agent_action(
        &self,
        agent_id: Option<&str>,
        host_id: Option<&str>,
        session_id: Option<&str>,
        action: &'static str,
        outcome: AuditOutcome,
        reason_code: &'static str,
    ) -> AuditRecord {
        self.push(AuditRecord {
            event_id: self.next_id.fetch_add(1, Ordering::SeqCst),
            timestamp_unix_ms: now_unix_ms(),
            caller_ref: redact_identifier("agent", agent_id),
            host_ref: redact_identifier("host", host_id),
            session_ref: redact_identifier("session", session_id),
            action: action.to_string(),
            outcome,
            reason_code: reason_code.to_string(),
        })
    }

    pub fn record_control_event(
        &self,
        action: &'static str,
        host_id: Option<&str>,
        session_id: Option<&str>,
        reason_code: &'static str,
    ) -> AuditRecord {
        self.push(AuditRecord {
            event_id: self.next_id.fetch_add(1, Ordering::SeqCst),
            timestamp_unix_ms: now_unix_ms(),
            caller_ref: "user:local".to_string(),
            host_ref: redact_identifier("host", host_id),
            session_ref: redact_identifier("session", session_id),
            action: action.to_string(),
            outcome: AuditOutcome::Control,
            reason_code: reason_code.to_string(),
        })
    }

    fn push(&self, record: AuditRecord) -> AuditRecord {
        if let Some(path) = &self.file_path {
            let _guard = self.file_lock.lock();
            if let Err(err) = append_jsonl(path, &record) {
                self.write_errors.fetch_add(1, Ordering::SeqCst);
                tracing::warn!(kind = ?err.kind(), "failed to append redacted MCP audit record");
            }
        }
        let mut recent = self.recent.lock();
        if recent.len() >= MAX_IN_MEMORY_RECORDS {
            recent.pop_front();
        }
        recent.push_back(record.clone());
        record
    }

    pub fn recent(&self, limit: usize) -> Vec<AuditRecord> {
        let recent = self.recent.lock();
        recent.iter().rev().take(limit).cloned().collect()
    }
}

fn append_jsonl(path: &Path, record: &AuditRecord) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut options = OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    let mut line = serde_json::to_string(record)
        .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
    line.push('\n');
    // Write the entire JSON line + trailing newline in a single write call.
    file.write_all(line.as_bytes())?;
    Ok(())
}
