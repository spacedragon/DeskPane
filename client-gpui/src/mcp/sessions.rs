//! Live session registry shared between the GPUI app, user terminal tabs, and
//! the local MCP service.
//!
//! Reuses `TerminalConnection` and `TerminalEmulator` directly for both
//! user-opened terminal tabs and MCP-opened independent terminal sessions.

use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use deskpane_protocol::ErrorCode;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::sync::{mpsc, oneshot, watch};
use uuid::Uuid;

pub type TerminalSinkFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

use crate::model::state::ControlState;
use crate::model::store::{ClientStoreData, PairedHostRecord, is_visit};
use crate::model::terminal::{TerminalEmulator, refusal_ends_shell};
use crate::transport::client::shared_runtime;
use crate::transport::{
    HostTransport, InputRejected, OutboundGuard, TerminalClientEvent, TerminalConnection,
    TerminalResumeState,
};

use super::activity::{CancelReason, CancellationHandle};

const DEFAULT_COLS: u16 = 100;
const DEFAULT_ROWS: u16 = 30;
const MAX_OUTPUT_HISTORY_BYTES: usize = 128 * 1024;
const OPEN_TIMEOUT: Duration = Duration::from_secs(12);
const CONTROL_CONFIRM_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_READ_WAIT: Duration = Duration::from_secs(10);
const MAX_RECONNECT_DELAY: Duration = Duration::from_secs(4);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionKind {
    Terminal,
    Desktop,
    SingleApp,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TerminalOwner {
    /// Interactive terminal tab opened by the user in DeskPane.
    UserTab,
    /// Independent terminal opened by an authorized local MCP agent.
    Mcp,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TerminalSessionStatus {
    Connecting,
    Online,
    Reconnecting,
    Exited,
    Disconnected,
}

/// Credential-free Host descriptor returned by `list_devices`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PublicDeviceInfo {
    pub host_id: String,
    pub host_name: String,
    pub connection_path: String,
    pub desktop_session_open: bool,
    pub terminal_session_count: usize,
}

/// Credential-free session descriptor returned by `list_sessions`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PublicSessionInfo {
    pub session_id: String,
    pub host_id: String,
    pub kind: SessionKind,
    pub owner: Option<TerminalOwner>,
    pub status: String,
    pub cols: Option<u16>,
    pub rows: Option<u16>,
    pub output_seq: Option<u64>,
    pub connection_generation: Option<u64>,
}

/// Snapshot returned by `terminal_read`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TerminalReadSnapshot {
    pub session_id: String,
    pub host_id: String,
    pub status: TerminalSessionStatus,
    pub cols: u16,
    pub rows: u16,
    pub output_seq: u64,
    pub truncated: bool,
    pub exit_code: Option<i32>,
    pub visible_text: String,
    pub recent_output: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TerminalOpError {
    HostNotPaired,
    SessionNotFound,
    NotConnected,
    InputTooLarge,
    HostRefused(Option<ErrorCode>),
    Timeout,
    CloseUnconfirmed,
    Cancelled(CancelReason),
    TransportUnavailable,
}

impl TerminalOpError {
    pub const fn reason_code(&self) -> &'static str {
        match self {
            Self::HostNotPaired => "host_not_paired",
            Self::SessionNotFound => "session_not_found",
            Self::NotConnected => "terminal_not_connected",
            Self::InputTooLarge => "terminal_input_too_large",
            Self::HostRefused(_) => "host_refused",
            Self::Timeout => "terminal_timeout",
            Self::CloseUnconfirmed => "close_unconfirmed",
            Self::Cancelled(reason) => reason.reason_code(),
            Self::TransportUnavailable => "transport_unavailable",
        }
    }

    pub fn message(&self) -> &'static str {
        match self {
            Self::HostNotPaired => "Host is not paired with DeskPane",
            Self::SessionNotFound => "Terminal session was not found",
            Self::NotConnected => "Terminal session is not connected",
            Self::InputTooLarge => "Terminal input exceeds the 1 MiB limit",
            Self::HostRefused(_) => "Host refused the terminal request",
            Self::Timeout => "Timed out waiting for the remote terminal",
            Self::CloseUnconfirmed => "Remote terminal close could not be confirmed on the Host",
            Self::Cancelled(reason) => reason.message(),
            Self::TransportUnavailable => "Client transport is not available",
        }
    }
}

#[derive(Debug, Clone)]
pub struct DesktopSessionSnapshot {
    pub pairing_generation: Uuid,
    pub host_id: String,
    pub control_state: ControlState,
}

#[derive(Debug, Clone)]
struct OutputChunk {
    seq: u64,
    text: String,
}

/// Shared terminal state updated either by `TerminalWorkspaceView` (for user tabs)
/// or by the MCP terminal task (for MCP-opened independent terminals).
pub struct TerminalMirror {
    pub session_id: String,
    pub host_id: String,
    pub owner: TerminalOwner,
    inner: Mutex<TerminalMirrorInner>,
    version: AtomicU64,
    version_tx: watch::Sender<u64>,
}

struct TerminalMirrorInner {
    status: TerminalSessionStatus,
    closed: bool,
    cols: u16,
    rows: u16,
    remote_session_id: Option<String>,
    connection_generation: u64,
    output_seq: u64,
    truncated: bool,
    exit_code: Option<i32>,
    refusal_code: Option<ErrorCode>,
    visible_text: String,
    chunks: VecDeque<OutputChunk>,
    chunks_bytes: usize,
    /// At most three bytes of the scalar crossing the next frame boundary.
    utf8_suffix: Vec<u8>,
}

/// Attribute each character to the sequence that completes it. A reader
/// advancing after_seq past the first bytes will then see it exactly once.
fn decode_output(suffix: &mut Vec<u8>, bytes: &[u8]) -> String {
    let mut joined = std::mem::take(suffix);
    let bytes = if joined.is_empty() {
        bytes
    } else {
        joined.extend_from_slice(bytes);
        &joined
    };
    let mut text = String::with_capacity(bytes.len());
    let mut chunks = bytes.utf8_chunks().peekable();
    while let Some(chunk) = chunks.next() {
        text.push_str(chunk.valid());
        let invalid = chunk.invalid();
        if invalid.is_empty() {
            continue;
        }
        // Only an incomplete final scalar can become valid in a later frame.
        if chunks.peek().is_none()
            && std::str::from_utf8(invalid).is_err_and(|error| error.error_len().is_none())
        {
            suffix.extend_from_slice(invalid);
        } else {
            text.push(char::REPLACEMENT_CHARACTER);
        }
    }
    text
}

impl TerminalMirror {
    pub fn new(
        session_id: String,
        host_id: String,
        owner: TerminalOwner,
        cols: u16,
        rows: u16,
    ) -> Self {
        let (version_tx, _) = watch::channel(0u64);
        Self {
            session_id,
            host_id,
            owner,
            inner: Mutex::new(TerminalMirrorInner {
                status: TerminalSessionStatus::Connecting,
                closed: false,
                cols: cols.max(1),
                rows: rows.max(1),
                remote_session_id: None,
                connection_generation: 0,
                output_seq: 0,
                truncated: false,
                exit_code: None,
                refusal_code: None,
                visible_text: String::new(),
                chunks: VecDeque::new(),
                chunks_bytes: 0,
                utf8_suffix: Vec::new(),
            }),
            version: AtomicU64::new(0),
            version_tx,
        }
    }

    fn bump_version(&self) {
        let next = self.version.fetch_add(1, Ordering::SeqCst) + 1;
        let _ = self.version_tx.send(next);
    }

    pub fn subscribe(&self) -> watch::Receiver<u64> {
        self.version_tx.subscribe()
    }

    pub fn mark_closed(&self) {
        let mut inner = self.inner.lock();
        inner.closed = true;
        inner.utf8_suffix.clear();
        if matches!(
            inner.status,
            TerminalSessionStatus::Connecting
                | TerminalSessionStatus::Online
                | TerminalSessionStatus::Reconnecting
        ) {
            inner.status = TerminalSessionStatus::Disconnected;
        }
        drop(inner);
        self.bump_version();
    }

    pub fn is_closed(&self) -> bool {
        self.inner.lock().closed
    }

    pub fn set_status(
        &self,
        status: TerminalSessionStatus,
        generation: u64,
        remote_session_id: Option<String>,
        exit_code: Option<i32>,
        refusal_code: Option<ErrorCode>,
    ) {
        let mut inner = self.inner.lock();
        inner.status = status;
        // A disconnected user tab may still resume the same shell manually.
        if status == TerminalSessionStatus::Exited {
            inner.utf8_suffix.clear();
        }
        if generation > 0 {
            inner.connection_generation = generation;
        }
        if remote_session_id.is_some() {
            inner.remote_session_id = remote_session_id;
        }
        if exit_code.is_some() {
            inner.exit_code = exit_code;
        }
        if refusal_code.is_some() {
            inner.refusal_code = refusal_code;
        }
        drop(inner);
        self.bump_version();
    }

    pub fn set_size(&self, cols: u16, rows: u16) {
        let mut inner = self.inner.lock();
        inner.cols = cols.max(1);
        inner.rows = rows.max(1);
        drop(inner);
        self.bump_version();
    }

    pub fn record_output(
        &self,
        seq: u64,
        bytes: &[u8],
        truncated: bool,
        visible_text: String,
        cols: u16,
        rows: u16,
    ) {
        let mut inner = self.inner.lock();
        if seq <= inner.output_seq {
            return;
        }
        let gap = seq != inner.output_seq + 1;
        inner.output_seq = seq;
        inner.cols = cols.max(1);
        inner.rows = rows.max(1);
        if truncated || gap {
            inner.truncated = true;
            inner.chunks.clear();
            inner.chunks_bytes = 0;
            inner.utf8_suffix.clear();
        }
        let text = decode_output(&mut inner.utf8_suffix, bytes);
        if !text.is_empty() {
            inner.chunks_bytes += text.len();
            inner.chunks.push_back(OutputChunk { seq, text });
            while inner.chunks_bytes > MAX_OUTPUT_HISTORY_BYTES {
                if let Some(dropped) = inner.chunks.pop_front() {
                    inner.chunks_bytes = inner.chunks_bytes.saturating_sub(dropped.text.len());
                    inner.truncated = true;
                } else {
                    break;
                }
            }
        }
        inner.visible_text = visible_text;
        drop(inner);
        self.bump_version();
    }

    pub fn status(&self) -> TerminalSessionStatus {
        self.inner.lock().status
    }

    pub fn output_seq(&self) -> u64 {
        self.inner.lock().output_seq
    }

    pub fn refusal_code(&self) -> Option<ErrorCode> {
        self.inner.lock().refusal_code
    }

    pub fn public_info(&self) -> PublicSessionInfo {
        let inner = self.inner.lock();
        PublicSessionInfo {
            session_id: self.session_id.clone(),
            host_id: self.host_id.clone(),
            kind: SessionKind::Terminal,
            owner: Some(self.owner),
            status: status_label(inner.status).to_string(),
            cols: Some(inner.cols),
            rows: Some(inner.rows),
            output_seq: Some(inner.output_seq),
            connection_generation: Some(inner.connection_generation),
        }
    }

    pub fn snapshot(&self, after_seq: Option<u64>) -> TerminalReadSnapshot {
        let inner = self.inner.lock();
        let after = after_seq.unwrap_or(0);
        let mut recent_output = String::new();
        for chunk in &inner.chunks {
            if chunk.seq > after {
                recent_output.push_str(&chunk.text);
            }
        }
        TerminalReadSnapshot {
            session_id: self.session_id.clone(),
            host_id: self.host_id.clone(),
            status: inner.status,
            cols: inner.cols,
            rows: inner.rows,
            output_seq: inner.output_seq,
            truncated: inner.truncated,
            exit_code: inner.exit_code,
            visible_text: inner.visible_text.clone(),
            recent_output,
        }
    }
}

const fn status_label(status: TerminalSessionStatus) -> &'static str {
    match status {
        TerminalSessionStatus::Connecting => "connecting",
        TerminalSessionStatus::Online => "online",
        TerminalSessionStatus::Reconnecting => "reconnecting",
        TerminalSessionStatus::Exited => "exited",
        TerminalSessionStatus::Disconnected => "disconnected",
    }
}

/// Abstract terminal control sink shared by user tabs and MCP-opened sessions.
///
/// Agent-originated actions supply an `OutboundGuard` bound to the original
/// grant instance and service epoch, re-checked right before execution or wire
/// transmission. `resize_guarded` and `close_guarded` are async so callers
/// await UI/driver confirmation before updating mirrors, writing subsequent
/// text, or finalizing session cleanup.
pub trait TerminalSink: Send + Sync {
    fn send_input(&self, bytes: &[u8]) -> Result<(), InputRejected>;
    fn send_input_guarded(
        &self,
        bytes: &[u8],
        allow: OutboundGuard,
    ) -> Result<(), InputRejected> {
        if !allow() {
            return Err(InputRejected::NotConnected);
        }
        self.send_input(bytes)
    }
    fn resize(&self, cols: u16, rows: u16);
    fn resize_guarded<'a>(
        &'a self,
        cols: u16,
        rows: u16,
        allow: OutboundGuard,
    ) -> TerminalSinkFuture<'a, Result<(), TerminalOpError>> {
        Box::pin(async move {
            if !allow() {
                return Err(TerminalOpError::Cancelled(CancelReason::Revoked));
            }
            self.resize(cols, rows);
            Ok(())
        })
    }
    fn close(&self);
    fn close_guarded<'a>(
        &'a self,
        allow: OutboundGuard,
    ) -> TerminalSinkFuture<'a, Result<(), TerminalOpError>> {
        Box::pin(async move {
            if !allow() {
                return Err(TerminalOpError::Cancelled(CancelReason::Revoked));
            }
            self.close();
            Ok(())
        })
    }
}

struct RegisteredTerminal {
    mirror: Arc<TerminalMirror>,
    sink: Arc<dyn TerminalSink>,
    /// Agent ID that opened this terminal (only set for `TerminalOwner::Mcp`).
    owner_agent: Option<String>,
}

struct PairedHostEntry {
    record: PairedHostRecord,
    // Drivers retain only this generation, never a second identity definition.
    // Removing and later restoring the same pairing must not revive a driver.
    generation: Uuid,
}

impl PairedHostEntry {
    // The record has already inherited any legacy TLS client ID. Encode the
    // same fields as same_pairing, without persisting credentials in policy.
    fn binding(&self) -> [u8; 32] {
        let record = &self.record;
        let mut hash = Sha256::new();
        hash.update(b"DeskPane MCP pairing v1");
        for field in [
            Some(&record.host_id),
            Some(&record.cert_fingerprint),
            Some(&record.auth_token),
            record.client_id.as_ref(),
        ] {
            if let Some(value) = field {
                hash.update((value.len() as u64).to_be_bytes());
                hash.update(value.as_bytes());
            } else {
                hash.update(u64::MAX.to_be_bytes());
            }
        }
        hash.finalize().into()
    }
}

struct RegistryState {
    client_id: String,
    client_name: String,
    hosts: HashMap<String, PairedHostEntry>,
    desktop: Option<DesktopSessionSnapshot>,
    terminals: HashMap<String, RegisteredTerminal>,
}

/// Callback used by the MCP runtime to know whether a disconnected MCP-owned
/// terminal session is still permitted to auto-resume.
pub type ResumeGate = Arc<dyn Fn(&str, &str) -> bool + Send + Sync>;

/// Callback invoked when an MCP-owned terminal driver ends (natural exit or
/// non-retryable disconnect). Only a Host-confirmed natural exit can finish
/// reads which already have a reference to the mirror.
pub type EndedCallback = Arc<dyn Fn(&str, &str, bool) + Send + Sync>;

pub struct SessionRegistry {
    state: Mutex<RegistryState>,
    transport: Mutex<Option<Arc<dyn HostTransport>>>,
    next_session_num: AtomicU64,
}

impl Default for SessionRegistry {
    fn default() -> Self {
        Self::new(String::new(), "Mac".to_string(), None)
    }
}

impl SessionRegistry {
    pub fn new(
        client_id: String,
        client_name: String,
        transport: Option<Arc<dyn HostTransport>>,
    ) -> Self {
        Self {
            state: Mutex::new(RegistryState {
                client_id,
                client_name,
                hosts: HashMap::new(),
                desktop: None,
                terminals: HashMap::new(),
            }),
            transport: Mutex::new(transport),
            next_session_num: AtomicU64::new(1),
        }
    }

    pub fn set_transport(&self, transport: Arc<dyn HostTransport>) {
        *self.transport.lock() = Some(transport);
    }

    /// Synchronizes paired Hosts from `ClientStoreData`.
    /// Returns the list of Host IDs whose pairing was removed OR whose pairing
    /// identity/token changed (so the caller can immediately revoke grants).
    pub fn sync_paired_hosts(&self, data: &ClientStoreData) -> Vec<String> {
        self.update_pairings(data, |_| {})
    }

    pub(super) fn update_pairings(
        &self,
        data: &ClientStoreData,
        invalidate: impl Fn(&str),
    ) -> Vec<String> {
        let mut state = self.state.lock();
        state.client_id = data.client_id.clone();
        state.client_name = data.client_name.clone();

        let mut next = HashMap::new();
        for host in &data.hosts {
            // Never expose temporary guest visits to local MCP agents.
            if is_visit(&host.host_id)
                || host.host_id.trim().is_empty()
                || host.cert_fingerprint.trim().is_empty()
                || host.auth_token.trim().is_empty()
            {
                continue;
            }
            // Freeze the inherited TLS client ID before comparing. A new
            // installation ID must not retroactively change the old record.
            let record = host.effective_pairing(&data.client_id).into_owned();
            if record
                .client_id
                .as_ref()
                .is_some_and(|id| id.trim().is_empty())
            {
                continue;
            }
            let generation = state
                .hosts
                .get(&record.host_id)
                .filter(|old| old.record.same_pairing(&record))
                .map_or_else(Uuid::new_v4, |old| old.generation);
            next.insert(
                record.host_id.clone(),
                PairedHostEntry { record, generation },
            );
        }

        let mut invalidated = Vec::new();
        for (host_id, old) in &state.hosts {
            if next
                .get(host_id)
                .is_none_or(|new| new.generation != old.generation)
            {
                // Revoke before making replacement credentials available.
                invalidate(host_id);
                invalidated.push(host_id.clone());
            }
        }
        // Unpublish all stale state before exposing the replacement pairing.
        // Only MCP owns a shell's lifetime. Detach user mirrors without
        // touching the user's live terminal connection or desktop.
        let mut managed = Vec::new();
        if !invalidated.is_empty() {
            if state
                .desktop
                .as_ref()
                .is_some_and(|d| invalidated.contains(&d.host_id))
            {
                state.desktop = None;
            }
            state.terminals.retain(|_, entry| {
                if !invalidated.contains(&entry.mirror.host_id) {
                    return true;
                }
                if entry.mirror.owner == TerminalOwner::Mcp {
                    managed.push((entry.mirror.clone(), entry.sink.clone()));
                }
                false
            });
        }
        state.hosts = next;
        drop(state);
        for (mirror, sink) in managed {
            mirror.mark_closed();
            sink.close();
        }
        invalidated
    }

    pub fn set_desktop_session(&self, snapshot: Option<DesktopSessionSnapshot>) {
        let mut state = self.state.lock();
        if let Some(desktop) = &snapshot
            && state
                .hosts
                .get(&desktop.host_id)
                .is_none_or(|entry| entry.generation != desktop.pairing_generation)
        {
            return;
        }
        state.desktop = snapshot;
    }

    /// Capture once when a desktop dial or terminal workspace starts. A late
    /// report must never obtain a fresh generation just by naming a Host.
    pub fn pairing_for(&self, record: &PairedHostRecord, client_id: &str) -> Option<Uuid> {
        let pairing = record.effective_pairing(client_id);
        self.state
            .lock()
            .hosts
            .get(&record.host_id)
            .filter(|entry| entry.record.same_pairing(&pairing))
            .map(|entry| entry.generation)
    }

    pub fn is_host_paired(&self, host_id: &str) -> bool {
        self.state.lock().hosts.contains_key(host_id)
    }

    fn pairing_generation(&self, host_id: &str) -> Option<Uuid> {
        self.state.lock().hosts.get(host_id).map(|entry| entry.generation)
    }

    pub(super) fn pairing_bindings(&self) -> HashMap<String, [u8; 32]> {
        self.state
            .lock()
            .hosts
            .iter()
            .map(|(id, h)| (id.clone(), h.binding()))
            .collect()
    }

    // Serialize grant creation with replacement and revocation of this pairing.
    pub(super) fn with_pairing<T>(
        &self,
        host_id: &str,
        grant: impl FnOnce([u8; 32]) -> T,
    ) -> Option<T> {
        let state = self.state.lock();
        state.hosts.get(host_id).map(|host| grant(host.binding()))
    }

    pub fn list_public_devices(&self, allowed_host_ids: &[String]) -> Vec<PublicDeviceInfo> {
        let state = self.state.lock();
        let mut out = Vec::new();
        for host_id in allowed_host_ids {
            let Some(entry) = state.hosts.get(host_id) else {
                continue;
            };
            let terminal_session_count = state
                .terminals
                .values()
                .filter(|t| t.mirror.host_id == *host_id)
                .count();
            let desktop_session_open = state
                .desktop
                .as_ref()
                .is_some_and(|d| d.host_id == *host_id);
            out.push(PublicDeviceInfo {
                host_id: entry.record.host_id.clone(),
                host_name: entry.record.host_name.clone(),
                connection_path: entry.record.connection_path_label().to_string(),
                desktop_session_open,
                terminal_session_count,
            });
        }
        out.sort_by(|a, b| a.host_id.cmp(&b.host_id));
        out
    }

    pub fn list_public_sessions(&self, allowed_host_ids: &[String]) -> Vec<PublicSessionInfo> {
        let state = self.state.lock();
        let mut out = Vec::new();
        for host_id in allowed_host_ids {
            if !state.hosts.contains_key(host_id) {
                continue;
            }
            if let Some(desktop) = &state.desktop
                && desktop.host_id == *host_id
            {
                let status = match desktop.control_state {
                    ControlState::Controlling => "controlling",
                    ControlState::ViewOnly => "view_only",
                    ControlState::Paused => "paused",
                };
                out.push(PublicSessionInfo {
                    session_id: format!("desktop:{host_id}"),
                    host_id: host_id.clone(),
                    kind: SessionKind::Desktop,
                    owner: None,
                    status: status.to_string(),
                    cols: None,
                    rows: None,
                    output_seq: None,
                    connection_generation: None,
                });
            }
            for term in state.terminals.values() {
                if term.mirror.host_id == *host_id {
                    out.push(term.mirror.public_info());
                }
            }
        }
        out.sort_by(|a, b| {
            a.host_id
                .cmp(&b.host_id)
                .then_with(|| a.session_id.cmp(&b.session_id))
        });
        out
    }

    /// Returns all currently known terminal sessions across all paired Hosts
    /// (used by the local DeskPane settings UI for granting per-session access).
    pub fn list_all_terminal_sessions_for_ui(&self) -> Vec<PublicSessionInfo> {
        let state = self.state.lock();
        let mut out: Vec<_> = state
            .terminals
            .values()
            .map(|t| t.mirror.public_info())
            .collect();
        out.sort_by(|a, b| {
            a.host_id
                .cmp(&b.host_id)
                .then_with(|| a.session_id.cmp(&b.session_id))
        });
        out
    }

    /// Registers a user-opened terminal tab from `TerminalWorkspaceView` using
    /// a caller-constructed `TerminalMirror` shared with the tab's sink.
    pub fn register_user_terminal_with_mirror(
        &self,
        pairing_generation: Uuid,
        mirror: Arc<TerminalMirror>,
        sink: Arc<dyn TerminalSink>,
    ) {
        let mut state = self.state.lock();
        if state
            .hosts
            .get(&mirror.host_id)
            .is_none_or(|h| h.generation != pairing_generation)
        {
            return;
        }
        state.terminals.insert(
            mirror.session_id.clone(),
            RegisteredTerminal {
                mirror,
                sink,
                owner_agent: None,
            },
        );
    }

    /// Reopening a tab can only replace its own still-registered mirror. An
    /// old workspace cannot publish a new shell after pairing invalidation.
    pub fn replace_user_terminal(
        &self,
        old_mirror: &Arc<TerminalMirror>,
        new_mirror: Arc<TerminalMirror>,
        new_sink: Arc<dyn TerminalSink>,
    ) {
        let mut state = self.state.lock();
        if old_mirror.host_id != new_mirror.host_id
            || !state
                .terminals
                .get(&old_mirror.session_id)
                .is_some_and(|old| Arc::ptr_eq(&old.mirror, old_mirror))
        {
            return;
        }
        state.terminals.remove(&old_mirror.session_id);
        old_mirror.mark_closed();
        state.terminals.insert(
            new_mirror.session_id.clone(),
            RegisteredTerminal {
                mirror: new_mirror,
                sink: new_sink,
                owner_agent: None,
            },
        );
    }

    /// Unregisters a terminal session and wakes any pending readers.
    pub fn unregister_terminal(&self, session_id: &str) -> Option<(String, TerminalOwner)> {
        self.state.lock().terminals.remove(session_id).map(|entry| {
            entry.mirror.mark_closed();
            (entry.mirror.host_id.clone(), entry.mirror.owner)
        })
    }

    /// Closes and removes all MCP-owned terminal sessions (never touches user tabs).
    /// Returns `(host_id, session_id)` pairs that were closed.
    pub fn close_all_mcp_terminals(&self, host_filter: Option<&str>) -> Vec<(String, String)> {
        let to_close: Vec<(String, String, Arc<TerminalMirror>, Arc<dyn TerminalSink>)> = {
            let mut state = self.state.lock();
            let ids: Vec<(String, String)> = state
                .terminals
                .iter()
                .filter(|(_, entry)| {
                    entry.mirror.owner == TerminalOwner::Mcp
                        && host_filter.is_none_or(|h| entry.mirror.host_id == h)
                })
                .map(|(id, entry)| (entry.mirror.host_id.clone(), id.clone()))
                .collect();
            let mut sinks = Vec::with_capacity(ids.len());
            for (host_id, id) in ids {
                if let Some(entry) = state.terminals.remove(&id) {
                    sinks.push((host_id, id, entry.mirror, entry.sink));
                }
            }
            sinks
        };
        let mut closed = Vec::with_capacity(to_close.len());
        for (host_id, id, mirror, sink) in to_close {
            mirror.mark_closed();
            sink.close();
            closed.push((host_id, id));
        }
        closed
    }

    /// Closes MCP-owned terminals whose predicate returns `false`.
    /// Predicate receives `(host_id, session_id, owner_agent_id)`.
    pub fn retain_mcp_terminals(
        &self,
        keep: impl Fn(&str, &str, Option<&str>) -> bool,
    ) -> Vec<(String, String)> {
        let to_close: Vec<(String, String, Arc<TerminalMirror>, Arc<dyn TerminalSink>)> = {
            let mut state = self.state.lock();
            let ids: Vec<(String, String)> = state
                .terminals
                .iter()
                .filter(|(id, entry)| {
                    entry.mirror.owner == TerminalOwner::Mcp
                        && !keep(&entry.mirror.host_id, id, entry.owner_agent.as_deref())
                })
                .map(|(id, entry)| (entry.mirror.host_id.clone(), id.clone()))
                .collect();
            let mut sinks = Vec::with_capacity(ids.len());
            for (host_id, id) in ids {
                if let Some(entry) = state.terminals.remove(&id) {
                    sinks.push((host_id, id, entry.mirror, entry.sink));
                }
            }
            sinks
        };
        let mut closed = Vec::with_capacity(to_close.len());
        for (host_id, id, mirror, sink) in to_close {
            mirror.mark_closed();
            sink.close();
            closed.push((host_id, id));
        }
        closed
    }

    /// Looks up a terminal session and confirms it belongs to `host_id`.
    fn lookup_terminal(
        &self,
        host_id: &str,
        session_id: &str,
    ) -> Result<(Arc<TerminalMirror>, Arc<dyn TerminalSink>), TerminalOpError> {
        let state = self.state.lock();
        if !state.hosts.contains_key(host_id) {
            return Err(TerminalOpError::HostNotPaired);
        }
        let Some(entry) = state.terminals.get(session_id) else {
            return Err(TerminalOpError::SessionNotFound);
        };
        if entry.mirror.host_id != host_id {
            return Err(TerminalOpError::SessionNotFound);
        }
        Ok((Arc::clone(&entry.mirror), Arc::clone(&entry.sink)))
    }

    /// Opens a brand-new independent terminal session on `host_id` reusing the
    /// real `TerminalConnection` and `TerminalEmulator`.
    #[allow(clippy::too_many_arguments)]
    pub async fn open_mcp_terminal(
        self: &Arc<Self>,
        owner_agent: String,
        host_id: &str,
        cols: Option<u16>,
        rows: Option<u16>,
        resume_gate: ResumeGate,
        on_ended: EndedCallback,
        mut cancel: CancellationHandle,
    ) -> Result<PublicSessionInfo, TerminalOpError> {
        let (record, client_id, client_name, pairing_generation) = {
            let state = self.state.lock();
            let Some(entry) = state.hosts.get(host_id) else {
                return Err(TerminalOpError::HostNotPaired);
            };
            (
                entry.record.clone(),
                state.client_id.clone(),
                state.client_name.clone(),
                entry.generation,
            )
        };
        let transport = self
            .transport
            .lock()
            .clone()
            .ok_or(TerminalOpError::TransportUnavailable)?;

        let cols = cols.unwrap_or(DEFAULT_COLS).clamp(20, 500);
        let rows = rows.unwrap_or(DEFAULT_ROWS).clamp(5, 200);
        let seq_num = self.next_session_num.fetch_add(1, Ordering::SeqCst);
        let session_id = format!("mcp-term:{seq_num}:{}", Uuid::new_v4().simple());

        let (connection, events) =
            TerminalConnection::new(record, client_id, client_name, transport);
        let connection = Arc::new(connection);
        let (stop_tx, stop_rx) = watch::channel(false);
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();

        let mirror = Arc::new(TerminalMirror::new(
            session_id.clone(),
            host_id.to_string(),
            TerminalOwner::Mcp,
            cols,
            rows,
        ));
        let sink = Arc::new(McpTerminalSink {
            connection: Arc::clone(&connection),
            mirror: Arc::clone(&mirror),
            stop_tx,
            cmd_tx,
        });

        if !resume_gate(host_id, &session_id) {
            return Err(TerminalOpError::Cancelled(CancelReason::Revoked));
        }
        {
            let mut state = self.state.lock();
            if state.hosts.get(host_id).is_none_or(|h| h.generation != pairing_generation) {
                return Err(TerminalOpError::HostNotPaired);
            }
            if let Some(reason) = cancel.reason() {
                return Err(TerminalOpError::Cancelled(reason));
            }
            state.terminals.insert(
                session_id.clone(),
                RegisteredTerminal {
                    mirror: Arc::clone(&mirror),
                    sink: sink.clone(),
                    owner_agent: Some(owner_agent),
                },
            );
            connection.connect((cols, rows), None);
        }

        let driver = McpTerminalDriver {
            registry: Arc::clone(self),
            session_id: session_id.clone(),
            host_id: host_id.to_string(),
            pairing_generation,
            connection: Arc::clone(&connection),
            mirror: Arc::clone(&mirror),
            emulator: TerminalEmulator::new(cols, rows),
            resume_gate,
            on_ended,
            remote_session_id: None,
            last_output_seq: 0,
            retention: Duration::ZERO,
            lost_at: None,
            attempts: 0,
        };
        shared_runtime().spawn(driver.run(events, stop_rx, cmd_rx));

        // Wait until the Host sends TerminalWelcome or refuses/cancels.
        let deadline = tokio::time::Instant::now() + OPEN_TIMEOUT;
        let mut version_rx = mirror.subscribe();
        loop {
            match mirror.status() {
                TerminalSessionStatus::Online => return Ok(mirror.public_info()),
                TerminalSessionStatus::Exited | TerminalSessionStatus::Disconnected => {
                    let code = mirror.refusal_code();
                    sink.close();
                    self.unregister_terminal(&session_id);
                    return Err(TerminalOpError::HostRefused(code));
                }
                TerminalSessionStatus::Connecting | TerminalSessionStatus::Reconnecting => {}
            }
            tokio::select! {
                biased;
                reason = cancel.cancelled() => {
                    sink.close();
                    self.unregister_terminal(&session_id);
                    return Err(TerminalOpError::Cancelled(reason));
                }
                () = tokio::time::sleep_until(deadline) => {
                    sink.close();
                    self.unregister_terminal(&session_id);
                    return Err(TerminalOpError::Timeout);
                }
                changed = version_rx.changed() => {
                    if changed.is_err() {
                        sink.close();
                        self.unregister_terminal(&session_id);
                        return Err(TerminalOpError::SessionNotFound);
                    }
                }
            }
        }
    }

    /// Reads visible text and recent output from a terminal session, optionally
    /// waiting up to `wait_ms` for new output past `after_seq` while racing
    /// immediately against revocation cancellation and concurrent session close.
    pub async fn read_terminal(
        &self,
        host_id: &str,
        session_id: &str,
        after_seq: Option<u64>,
        wait_ms: u64,
        mut cancel: CancellationHandle,
    ) -> Result<TerminalReadSnapshot, TerminalOpError> {
        let (mirror, _) = self.lookup_terminal(host_id, session_id)?;
        let wait = Duration::from_millis(wait_ms).min(MAX_READ_WAIT);
        if let Some(after) = after_seq
            && wait > Duration::ZERO
        {
            let mut version_rx = mirror.subscribe();
            let deadline = tokio::time::Instant::now() + wait;
            loop {
                if let Some(reason) = cancel.reason() {
                    return Err(TerminalOpError::Cancelled(reason));
                }
                if mirror.is_closed() {
                    return Err(TerminalOpError::SessionNotFound);
                }
                if mirror.output_seq() > after
                    || matches!(
                        mirror.status(),
                        TerminalSessionStatus::Exited | TerminalSessionStatus::Disconnected
                    )
                {
                    break;
                }
                tokio::select! {
                    biased;
                    reason = cancel.cancelled() => return Err(TerminalOpError::Cancelled(reason)),
                    () = tokio::time::sleep_until(deadline) => break,
                    changed = version_rx.changed() => {
                        if changed.is_err() {
                            return Err(TerminalOpError::SessionNotFound);
                        }
                    }
                }
            }
        }
        if let Some(reason) = cancel.reason() {
            return Err(TerminalOpError::Cancelled(reason));
        }
        if mirror.is_closed() {
            return Err(TerminalOpError::SessionNotFound);
        }
        Ok(mirror.snapshot(after_seq))
    }

    /// Writes input bytes to an online terminal session. Refuses if the session
    /// is disconnected/reconnecting (never buffers across reconnect) and guards
    /// queued outbound chunks with `allow` so revoked/stopped chunks are
    /// dropped before wire transmission.
    pub fn write_terminal(
        &self,
        host_id: &str,
        session_id: &str,
        bytes: &[u8],
        allow: OutboundGuard,
        cancel: &CancellationHandle,
    ) -> Result<usize, TerminalOpError> {
        if let Some(reason) = cancel.reason() {
            return Err(TerminalOpError::Cancelled(reason));
        }
        let (mirror, sink) = self.lookup_terminal(host_id, session_id)?;
        if mirror.status() != TerminalSessionStatus::Online {
            return Err(TerminalOpError::NotConnected);
        }
        if !allow() {
            return Err(TerminalOpError::Cancelled(CancelReason::Revoked));
        }
        sink.send_input_guarded(bytes, allow).map_err(|err| match err {
            InputRejected::NotConnected => TerminalOpError::NotConnected,
            InputRejected::TooLarge => TerminalOpError::InputTooLarge,
        })?;
        Ok(bytes.len())
    }

    /// Awaits UI/driver confirmation of a remote resize before returning,
    /// ensuring `TerminalMirror` dimensions update only after the resize is
    /// accepted and that any following `write_terminal` preserves
    /// resize-before-text ordering.
    pub async fn resize_terminal(
        &self,
        host_id: &str,
        session_id: &str,
        cols: u16,
        rows: u16,
        allow: OutboundGuard,
        cancel: &mut CancellationHandle,
    ) -> Result<(), TerminalOpError> {
        if let Some(reason) = cancel.reason() {
            return Err(TerminalOpError::Cancelled(reason));
        }
        let (mirror, sink) = self.lookup_terminal(host_id, session_id)?;
        if mirror.status() != TerminalSessionStatus::Online {
            return Err(TerminalOpError::NotConnected);
        }
        if !allow() {
            return Err(TerminalOpError::Cancelled(CancelReason::Revoked));
        }
        let cols = cols.clamp(20, 500);
        let rows = rows.clamp(5, 200);
        // The sink updates `mirror.set_size` on its serialized UI/driver thread
        // at the exact point the resize is applied, so an older confirmation
        // waking up late can never overwrite a newer resize's dimensions.
        tokio::select! {
            biased;
            reason = cancel.cancelled() => Err(TerminalOpError::Cancelled(reason)),
            res = tokio::time::timeout(
                CONTROL_CONFIRM_TIMEOUT,
                sink.resize_guarded(cols, rows, allow),
            ) => res.unwrap_or(Err(TerminalOpError::Timeout)),
        }
    }

    /// Awaits UI/driver confirmation that the terminal tab and shell were
    /// actually closed before returning `Ok(())`.
    pub async fn close_terminal(
        &self,
        host_id: &str,
        session_id: &str,
        allow: OutboundGuard,
        cancel: &mut CancellationHandle,
    ) -> Result<(), TerminalOpError> {
        if let Some(reason) = cancel.reason() {
            return Err(TerminalOpError::Cancelled(reason));
        }
        let (mirror, sink) = self.lookup_terminal(host_id, session_id)?;
        if !allow() {
            return Err(TerminalOpError::Cancelled(CancelReason::Revoked));
        }
        let outcome = tokio::select! {
            biased;
            reason = cancel.cancelled() => return Err(TerminalOpError::Cancelled(reason)),
            res = tokio::time::timeout(
                CONTROL_CONFIRM_TIMEOUT,
                sink.close_guarded(allow),
            ) => res.unwrap_or(Err(TerminalOpError::Timeout)),
        };
        if mirror.owner == TerminalOwner::Mcp
            && matches!(
                outcome,
                Ok(()) | Err(TerminalOpError::CloseUnconfirmed | TerminalOpError::Timeout)
            )
        {
            self.unregister_terminal(session_id);
        }
        outcome
    }
}

enum McpDriverCmd {
    Resize(
        u16,
        u16,
        Option<OutboundGuard>,
        Option<oneshot::Sender<Result<(), TerminalOpError>>>,
    ),
}

impl McpDriverCmd {
    fn apply(
        self,
        emulator: &mut TerminalEmulator,
        mirror: &TerminalMirror,
        connection: &TerminalConnection,
    ) {
        let Self::Resize(cols, rows, allow, reply) = self;
        // Both driver drains must discard requests whose waiter was dropped
        // by the timeout or cancellation branch before the driver ran.
        if reply.as_ref().is_some_and(oneshot::Sender::is_closed) {
            return;
        }
        let result = if allow.as_ref().is_some_and(|guard| !guard()) {
            Err(TerminalOpError::Cancelled(CancelReason::Revoked))
        } else {
            emulator.resize(cols, rows);
            mirror.set_size(cols, rows);
            if let Some(guard) = allow {
                connection.resize_guarded(cols, rows, guard);
            }
            Ok(())
        };
        if let Some(reply) = reply {
            let _ = reply.send(result);
        }
    }
}

struct McpTerminalSink {
    connection: Arc<TerminalConnection>,
    mirror: Arc<TerminalMirror>,
    stop_tx: watch::Sender<bool>,
    cmd_tx: mpsc::UnboundedSender<McpDriverCmd>,
}

impl TerminalSink for McpTerminalSink {
    fn send_input(&self, bytes: &[u8]) -> Result<(), InputRejected> {
        if self.mirror.status() != TerminalSessionStatus::Online {
            return Err(InputRejected::NotConnected);
        }
        self.connection.send_input(bytes)
    }

    fn send_input_guarded(
        &self,
        bytes: &[u8],
        allow: OutboundGuard,
    ) -> Result<(), InputRejected> {
        if self.mirror.status() != TerminalSessionStatus::Online {
            return Err(InputRejected::NotConnected);
        }
        self.connection.send_input_guarded(bytes, allow)
    }

    fn resize(&self, cols: u16, rows: u16) {
        let _ = self.cmd_tx.send(McpDriverCmd::Resize(cols, rows, None, None));
        self.connection.resize(cols, rows);
    }

    fn resize_guarded<'a>(
        &'a self,
        cols: u16,
        rows: u16,
        allow: OutboundGuard,
    ) -> TerminalSinkFuture<'a, Result<(), TerminalOpError>> {
        Box::pin(async move {
            let (tx, rx) = oneshot::channel();
            self.cmd_tx
                .send(McpDriverCmd::Resize(cols, rows, Some(allow), Some(tx)))
                .map_err(|_| TerminalOpError::SessionNotFound)?;
            rx.await.unwrap_or(Err(TerminalOpError::SessionNotFound))
        })
    }

    fn close(&self) {
        let _ = self.stop_tx.send(true);
        self.connection.close();
    }

    fn close_guarded<'a>(
        &'a self,
        allow: OutboundGuard,
    ) -> TerminalSinkFuture<'a, Result<(), TerminalOpError>> {
        Box::pin(async move {
            if !allow() {
                return Err(TerminalOpError::Cancelled(CancelReason::Revoked));
            }
            let status = self.mirror.status();
            let _ = self.stop_tx.send(true);
            if status == TerminalSessionStatus::Exited {
                self.mirror.mark_closed();
                return Ok(());
            }
            if status != TerminalSessionStatus::Online {
                self.connection.close();
                self.mirror.mark_closed();
                return Err(TerminalOpError::CloseUnconfirmed);
            }
            let outcome = self.connection.close_and_wait().await;
            self.mirror.mark_closed();
            match outcome {
                crate::transport::TerminalCloseOutcome::Confirmed => Ok(()),
                crate::transport::TerminalCloseOutcome::TransportFailed => {
                    Err(TerminalOpError::CloseUnconfirmed)
                }
                crate::transport::TerminalCloseOutcome::TimedOut => Err(TerminalOpError::Timeout),
            }
        })
    }
}

struct McpTerminalDriver {
    registry: Arc<SessionRegistry>,
    session_id: String,
    host_id: String,
    pairing_generation: Uuid,
    connection: Arc<TerminalConnection>,
    mirror: Arc<TerminalMirror>,
    emulator: TerminalEmulator,
    resume_gate: ResumeGate,
    on_ended: EndedCallback,
    remote_session_id: Option<String>,
    last_output_seq: u64,
    retention: Duration,
    lost_at: Option<Instant>,
    attempts: u32,
}

impl McpTerminalDriver {
    fn can_resume(&self) -> bool {
        self.registry.pairing_generation(&self.host_id) == Some(self.pairing_generation)
            && (self.resume_gate)(&self.host_id, &self.session_id)
    }

    async fn run(
        mut self,
        events: async_channel::Receiver<crate::transport::TerminalEvent>,
        mut stop_rx: watch::Receiver<bool>,
        mut cmd_rx: mpsc::UnboundedReceiver<McpDriverCmd>,
    ) {
        let mut reconnect_at: Option<tokio::time::Instant> = None;

        loop {
            if *stop_rx.borrow() {
                break;
            }
            tokio::select! {
                biased;
                changed = stop_rx.changed() => {
                    if changed.is_err() || *stop_rx.borrow() {
                        break;
                    }
                }
                Some(cmd) = cmd_rx.recv() => {
                    cmd.apply(&mut self.emulator, &self.mirror, &self.connection);
                }
                () = async {
                    if let Some(deadline) = reconnect_at {
                        tokio::time::sleep_until(deadline).await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => {
                    reconnect_at = None;
                    if !self.can_resume() {
                        self.mirror.set_status(
                            TerminalSessionStatus::Disconnected,
                            0,
                            None,
                            None,
                            None,
                        );
                        break;
                    }
                    let resume = self.remote_session_id.clone().map(|session_id| {
                        TerminalResumeState {
                            session_id,
                            after_output_seq: self.last_output_seq,
                        }
                    });
                    self.connection.connect(self.emulator.size(), resume);
                }
                event = events.recv() => {
                    let Ok(event) = event else {
                        break;
                    };
                    if !self.connection.is_current(event.generation) {
                        continue;
                    }
                    match event.event {
                        TerminalClientEvent::Connecting => {
                            if self.lost_at.is_none() {
                                self.mirror.set_status(
                                    TerminalSessionStatus::Connecting,
                                    event.generation,
                                    None,
                                    None,
                                    None,
                                );
                            }
                        }
                        TerminalClientEvent::Ready(welcome) => {
                            if !self.can_resume() {
                                self.connection.close();
                                self.mirror.set_status(
                                    TerminalSessionStatus::Disconnected,
                                    event.generation,
                                    None,
                                    None,
                                    None,
                                );
                                break;
                            }
                            if !welcome.resumed {
                                self.emulator.reset();
                                self.last_output_seq = 0;
                            }
                            self.remote_session_id = Some(welcome.session_id.clone());
                            self.retention = Duration::from_millis(welcome.retention_ms);
                            self.lost_at = None;
                            self.attempts = 0;
                            if self.emulator.size() != (welcome.cols, welcome.rows) {
                                self.emulator.resize(welcome.cols, welcome.rows);
                            }
                            self.mirror.set_size(welcome.cols, welcome.rows);
                            self.mirror.set_status(
                                TerminalSessionStatus::Online,
                                event.generation,
                                Some(welcome.session_id),
                                None,
                                None,
                            );
                        }
                        TerminalClientEvent::Output { seq, bytes, truncated } => {
                            // Apply any queued remote resize before wrapping the next output.
                            while let Ok(cmd) = cmd_rx.try_recv() {
                                cmd.apply(&mut self.emulator, &self.mirror, &self.connection);
                            }
                            if seq <= self.last_output_seq {
                                continue;
                            }
                            self.last_output_seq = seq;
                            if truncated {
                                self.emulator.reset();
                            }
                            let replies = self.emulator.process(&bytes);
                            if !replies.is_empty() {
                                let _ = self.connection.send_input(&replies);
                            }
                            let (cols, rows) = self.emulator.size();
                            self.mirror.record_output(
                                seq,
                                &bytes,
                                truncated,
                                self.emulator.visible_text(),
                                cols,
                                rows,
                            );
                        }
                        TerminalClientEvent::Exit(exit) => {
                            // Unpublish before waking readers. Only callers
                            // already holding this mirror can see the final
                            // snapshot. Explicit close still marks it closed.
                            let removed = self.registry.state.lock().terminals.remove(&self.session_id);
                            if removed.is_none() || *stop_rx.borrow() {
                                self.mirror.mark_closed();
                                break;
                            }
                            self.mirror.set_status(
                                TerminalSessionStatus::Exited,
                                event.generation,
                                None,
                                exit.exit_code,
                                None,
                            );
                            self.connection.close();
                            (self.on_ended)(&self.host_id, &self.session_id, true);
                            return;
                        }
                        TerminalClientEvent::Disconnected { code, retryable, .. } => {
                            if code.is_some_and(refusal_ends_shell) {
                                self.remote_session_id = None;
                            }
                            let can_retry = retryable
                                && self.remote_session_id.is_some()
                                && self.can_resume();
                            if can_retry {
                                let lost_at = *self.lost_at.get_or_insert_with(Instant::now);
                                if lost_at.elapsed() < self.retention {
                                    let delay = Duration::from_millis(
                                        250u64.saturating_mul(1u64 << self.attempts.min(4)),
                                    )
                                    .min(MAX_RECONNECT_DELAY);
                                    self.attempts = self.attempts.saturating_add(1);
                                    self.mirror.set_status(
                                        TerminalSessionStatus::Reconnecting,
                                        event.generation,
                                        None,
                                        None,
                                        code,
                                    );
                                    reconnect_at = Some(tokio::time::Instant::now() + delay);
                                    continue;
                                }
                            }
                            self.remote_session_id = None;
                            self.mirror.set_status(
                                TerminalSessionStatus::Disconnected,
                                event.generation,
                                None,
                                None,
                                code,
                            );
                            break;
                        }
                    }
                }
            }
        }
        self.connection.close();
        self.registry.unregister_terminal(&self.session_id);
        (self.on_ended)(&self.host_id, &self.session_id, false);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn mcp_driver_discards_unconsumed_resize_after_timeout() {
        let (connection, _) = TerminalConnection::new(
            PairedHostRecord {
                host_id: "test".into(),
                host_name: "Test".into(),
                address: "127.0.0.1".into(),
                port: 0,
                cert_fingerprint: "test".into(),
                auth_token: "test".into(),
                clipboard_enabled: false,
                selected_display_id: None,
                client_id: None,
                wake_interfaces: Vec::new(),
                power_capable: None,
            },
            "test".into(),
            "Test".into(),
            Arc::new(crate::transport::TlsTcpTransport),
        );
        let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel();
        let sink = McpTerminalSink {
            connection: Arc::new(connection),
            mirror: Arc::new(TerminalMirror::new(
                "tab".into(),
                "test".into(),
                TerminalOwner::Mcp,
                80,
                24,
            )),
            stop_tx: watch::channel(false).0,
            cmd_tx,
        };
        let mut emulator = TerminalEmulator::new(80, 24);
        let request = sink.resize_guarded(120, 40, Arc::new(|| true));
        assert!(
            tokio::time::timeout(CONTROL_CONFIRM_TIMEOUT, request)
                .await
                .is_err()
        );
        cmd_rx
            .try_recv()
            .unwrap()
            .apply(&mut emulator, &sink.mirror, &sink.connection);
        let snapshot = sink.mirror.snapshot(None);
        assert_eq!((snapshot.cols, snapshot.rows), (80, 24));
        assert_eq!(emulator.size(), (80, 24));

        let (result, ()) = tokio::join!(sink.resize_guarded(100, 32, Arc::new(|| true)), async {
            cmd_rx
                .recv()
                .await
                .unwrap()
                .apply(&mut emulator, &sink.mirror, &sink.connection);
        });
        result.unwrap();
        let snapshot = sink.mirror.snapshot(None);
        assert_eq!((snapshot.cols, snapshot.rows), (100, 32));
        assert_eq!(emulator.size(), (100, 32));
    }
}
