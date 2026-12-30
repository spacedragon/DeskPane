//! Granular, default-deny authorization policy for the local MCP service.
//!
//! Permissions are granted strictly per `(agent_id, host_id, action, scope)`.
//! Querying, reading terminal output, writing terminal input, closing a
//! terminal, single-application screenshots, and single-application input are
//! completely independent actions that never imply one another and never expand
//! to full-desktop control.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use parking_lot::{MappedRwLockWriteGuard, RwLock, RwLockWriteGuard};
use serde::{Deserialize, Serialize};
use tokio::sync::watch;
use uuid::Uuid;

/// Distinct capability domains enforced by the authorization model.
/// Permissions in one domain never grant or expand into another domain.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScopeDomain {
    Query,
    Terminal,
    SingleApp,
    /// Explicitly modeled so tests and checks can prove MCP never expands
    /// into full-desktop control.
    DesktopControl,
}

/// Every MCP action has its own explicit permission. None implies another.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpAction {
    // P2: Read-only discovery queries
    QueryDevices,
    QuerySessions,

    // P2: Independent terminal actions
    TerminalOpen,
    TerminalRead,
    TerminalWrite,
    TerminalClose,

    // P4: Remote single-application actions (separate from terminal and desktop)
    AppList,
    AppLaunch,
    AppAttachWindow,
    WindowCapture,
    WindowInput,
}

impl McpAction {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::QueryDevices => "list_devices",
            Self::QuerySessions => "list_sessions",
            Self::TerminalOpen => "terminal_open",
            Self::TerminalRead => "terminal_read",
            Self::TerminalWrite => "terminal_write",
            Self::TerminalClose => "terminal_close",
            Self::AppList => "list_apps",
            Self::AppLaunch => "launch_app",
            Self::AppAttachWindow => "attach_window",
            Self::WindowCapture => "capture_window",
            Self::WindowInput => "window_input",
        }
    }

    pub const fn domain(self) -> ScopeDomain {
        match self {
            Self::QueryDevices | Self::QuerySessions => ScopeDomain::Query,
            Self::TerminalOpen | Self::TerminalRead | Self::TerminalWrite | Self::TerminalClose => {
                ScopeDomain::Terminal
            }
            Self::AppList
            | Self::AppLaunch
            | Self::AppAttachWindow
            | Self::WindowCapture
            | Self::WindowInput => ScopeDomain::SingleApp,
        }
    }

    pub const fn is_p2(self) -> bool {
        matches!(
            self,
            Self::QueryDevices
                | Self::QuerySessions
                | Self::TerminalOpen
                | Self::TerminalRead
                | Self::TerminalWrite
                | Self::TerminalClose
        )
    }

    pub const fn requires_session_scope(self) -> bool {
        matches!(
            self,
            Self::TerminalRead | Self::TerminalWrite | Self::TerminalClose
        )
    }

    pub const fn requires_window_session_scope(self) -> bool {
        matches!(self, Self::WindowCapture | Self::WindowInput)
    }
}

/// Target scope attached to a grant. Session- and window-level actions never
/// accept wildcard grants.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum GrantScope {
    /// Applies to host-level actions (`QueryDevices`, `QuerySessions`, `TerminalOpen`, `AppList`).
    Host,
    /// Applies strictly to one terminal session ID on the authorized Host.
    Session { session_id: String },
    /// Applies strictly to launching one Host-issued opaque `app_id`.
    App { app_id: String },
    /// Applies strictly to attaching one Host-issued `window_id`.
    Window { window_id: String },
    /// Applies strictly to one attached single-app session and its specific window.
    WindowSession {
        session_id: String,
        window_id: String,
    },
}

impl GrantScope {
    pub fn matches_action(&self, action: McpAction) -> bool {
        match (action, self) {
            (
                McpAction::QueryDevices
                | McpAction::QuerySessions
                | McpAction::TerminalOpen
                | McpAction::AppList,
                Self::Host,
            ) => true,
            (
                McpAction::TerminalRead | McpAction::TerminalWrite | McpAction::TerminalClose,
                Self::Session { session_id },
            ) => !session_id.trim().is_empty(),
            (McpAction::AppLaunch, Self::App { app_id }) => !app_id.trim().is_empty(),
            (McpAction::AppAttachWindow, Self::Window { window_id }) => {
                !window_id.trim().is_empty()
            }
            (
                McpAction::WindowCapture | McpAction::WindowInput,
                Self::WindowSession {
                    session_id,
                    window_id,
                },
            ) => !session_id.trim().is_empty() && !window_id.trim().is_empty(),
            _ => false,
        }
    }

    pub fn session_id(&self) -> Option<&str> {
        match self {
            Self::Session { session_id } | Self::WindowSession { session_id, .. } => {
                Some(session_id.as_str())
            }
            Self::Host | Self::App { .. } | Self::Window { .. } => None,
        }
    }

    pub fn window_id(&self) -> Option<&str> {
        match self {
            Self::Window { window_id } | Self::WindowSession { window_id, .. } => {
                Some(window_id.as_str())
            }
            Self::Host | Self::Session { .. } | Self::App { .. } => None,
        }
    }
}

/// A registered local agent identity. Unknown agents are denied by default.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentRegistration {
    pub agent_id: String,
    pub label: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    pub created_at_unix_ms: u64,
}

fn default_true() -> bool {
    true
}

/// One explicit, revocable permission entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentGrant {
    pub grant_id: String,
    pub agent_id: String,
    pub host_id: String,
    pub action: McpAction,
    pub scope: GrantScope,
    pub granted_at_unix_ms: u64,
    #[serde(default)]
    pairing_binding: Option<[u8; 32]>,
}

/// Persisted local MCP policy (`<profile_dir>/mcp_policy.json`).
/// Defaults strictly to OFF with no agents and no grants.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpPolicyState {
    // Only an orderly shutdown writes true. A live process must consume
    // this checkpoint before serving, even if its next write will fail.
    #[serde(default)]
    clean_shutdown: bool,
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub emergency_stopped: bool,
    #[serde(default)]
    pub agents: Vec<AgentRegistration>,
    #[serde(default)]
    pub grants: Vec<AgentGrant>,
}

/// Snapshot read by the UI and runtime without holding the policy lock.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PolicySnapshot {
    pub unavailable: Option<PolicyUnavailable>,
    pub persistence_failed: bool,
    pub enabled: bool,
    pub emergency_stopped: bool,
    pub revision: u64,
    pub agents: Vec<AgentRegistration>,
    pub grants: Vec<AgentGrant>,
}

/// Proof of authorization bound to a specific grant instance AND the current
/// enabled service epoch. Once that grant is revoked or that service epoch
/// ends (disable / Stop All / shutdown), `is_still_valid()` permanently returns
/// `false` even if a new grant is later added or MCP is later re-enabled.
#[derive(Debug, Clone)]
pub struct AuthorizationLease {
    pub grant_id: String,
    pub policy_revision: u64,
    grant_active: Arc<AtomicBool>,
    service_active: Arc<AtomicBool>,
}

impl AuthorizationLease {
    pub fn is_still_valid(&self) -> bool {
        self.grant_active.load(Ordering::SeqCst) && self.service_active.load(Ordering::SeqCst)
    }
}

/// Structured, safe denial reasons (never contain secrets or terminal text).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DenialReason {
    McpDisabled,
    EmergencyStopped,
    UnknownAgent,
    AgentDisabled,
    HostNotPaired,
    ScopeMismatch,
    PermissionDenied,
    Revoked,
}

impl DenialReason {
    pub const fn reason_code(self) -> &'static str {
        match self {
            Self::McpDisabled => "mcp_disabled",
            Self::EmergencyStopped => "emergency_stopped",
            Self::UnknownAgent => "unknown_agent",
            Self::AgentDisabled => "agent_disabled",
            Self::HostNotPaired => "host_not_paired",
            Self::ScopeMismatch => "scope_mismatch",
            Self::PermissionDenied => "permission_denied",
            Self::Revoked => "revoked",
        }
    }

    pub const fn message(self) -> &'static str {
        match self {
            Self::McpDisabled => "Local MCP access is disabled in DeskPane",
            Self::EmergencyStopped => "All AI agent activity has been stopped by the user",
            Self::UnknownAgent => "Agent is not registered in DeskPane",
            Self::AgentDisabled => "Agent access has been disabled or revoked",
            Self::HostNotPaired => "Host is not paired with this DeskPane client",
            Self::ScopeMismatch => "Grant scope does not match the requested action",
            Self::PermissionDenied => "Permission denied for this agent, host, session, and action",
            Self::Revoked => "Authorization was revoked",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum PolicyUnavailable {
    #[error("waiting for another DeskPane instance to release MCP policy")]
    Waiting,
    #[error("could not lock or read MCP policy")]
    Read,
    #[error("invalid MCP policy file")]
    Invalid,
    #[error("MCP has shut down")]
    Closed,
}

#[derive(Debug, thiserror::Error)]
pub enum PolicyError {
    #[error(transparent)]
    Unavailable(#[from] PolicyUnavailable),
    #[error("agent_id must be a non-empty identifier")]
    InvalidAgentId,
    #[error("host_id must be non-empty")]
    InvalidHostId,
    #[error("Host has no verifiable pairing")]
    UnverifiedPairing,
    #[error("scope {scope:?} is not valid for action {action:?}")]
    InvalidScope {
        action: McpAction,
        scope: GrantScope,
    },
    #[error("unknown agent")]
    UnknownAgent,
    #[error("MCP policy I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("serialization error: {0}")]
    Json(#[from] serde_json::Error),
}

pub struct McpPolicyStore {
    file_path: PathBuf,
}

impl McpPolicyStore {
    pub fn new(file_path: PathBuf) -> Self {
        Self { file_path }
    }

    pub fn default_path() -> PathBuf {
        crate::platform::profile_dir().join("mcp_policy.json")
    }

    pub fn open_default() -> Self {
        Self::new(Self::default_path())
    }

    pub fn path(&self) -> &Path {
        &self.file_path
    }

    // The policy itself is atomically replaced on every save. Keep a stable
    // sibling inode for the entire ownership interval, including shutdown.
    fn try_lock(&self) -> std::io::Result<Option<fs::File>> {
        if let Some(parent) = self.file_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let file = fs::File::options()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(self.file_path.with_added_extension("lock"))?;
        match file.try_lock() {
            Ok(()) => Ok(Some(file)),
            Err(fs::TryLockError::WouldBlock) => Ok(None),
            Err(fs::TryLockError::Error(error)) => Err(error),
        }
    }

    pub fn load(&self) -> Result<McpPolicyState, PolicyError> {
        match fs::symlink_metadata(&self.file_path) {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Ok(McpPolicyState::default());
            }
            Err(err) => return Err(err.into()),
            Ok(meta) if !meta.is_file() => {
                return Err(std::io::Error::other("expected a regular MCP policy file").into());
            }
            Ok(_) => {}
        }
        Ok(serde_json::from_slice(&fs::read(&self.file_path)?)?)
    }

    fn save(&self, state: &McpPolicyState) -> std::io::Result<()> {
        use std::io::Write;
        let parent = self.file_path.parent().unwrap_or(Path::new("."));
        fs::create_dir_all(parent)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
        }
        let json = serde_json::to_vec_pretty(state)
            .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
        let mut temp = tempfile::NamedTempFile::new_in(parent)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = temp
                .as_file()
                .set_permissions(fs::Permissions::from_mode(0o600));
        }
        temp.write_all(&json)?;
        temp.as_file().sync_all()?;
        temp.persist(&self.file_path).map_err(|e| e.error)?;
        Ok(())
    }
}

struct LivePolicy {
    policy: McpPolicyState,
    // A disk-backed policy becomes writable only after a successful load.
    ownership: Result<Option<fs::File>, PolicyUnavailable>,
}

/// Thread-safe policy engine with monotonic revision tracking, permanent
/// per-grant and per-service-epoch revocation tokens, and instant notifications.
pub struct McpPolicyEngine {
    state: RwLock<LivePolicy>,
    tokens: RwLock<LeaseTokens>,
    store: Option<McpPolicyStore>,
    persistence_failed: AtomicBool,
    revision: AtomicU64,
    revision_tx: watch::Sender<u64>,
}

struct LeaseTokens {
    service_active: Arc<AtomicBool>,
    grants: HashMap<String, Arc<AtomicBool>>,
    // Natural exit removes the grant from policy immediately. Only readers
    // that already hold its token can finish. Weak entries let an explicit
    // revocation still invalidate those readers without retaining any output.
    finishing_reads: Vec<(AgentGrant, Weak<AtomicBool>)>,
}

impl LeaseTokens {
    fn from_state(state: &McpPolicyState) -> Self {
        let active = state.enabled && !state.emergency_stopped;
        let mut grants = HashMap::new();
        for g in &state.grants {
            grants.insert(g.grant_id.clone(), Arc::new(AtomicBool::new(true)));
        }
        Self {
            service_active: Arc::new(AtomicBool::new(active)),
            grants,
            finishing_reads: Vec::new(),
        }
    }

    fn invalidate_service_epoch(&mut self) {
        self.service_active.store(false, Ordering::SeqCst);
        self.finishing_reads.clear();
        self.service_active = Arc::new(AtomicBool::new(false));
    }

    fn start_new_service_epoch(&mut self) {
        self.service_active.store(false, Ordering::SeqCst);
        self.finishing_reads.clear();
        self.service_active = Arc::new(AtomicBool::new(true));
    }

    fn revoke_finishing_reads(
        &mut self,
        matches: impl Fn(&AgentGrant) -> bool,
    ) -> Option<AgentGrant> {
        let mut revoked = None;
        self.finishing_reads.retain(|(grant, weak)| {
            let Some(token) = weak.upgrade() else {
                return false;
            };
            if matches(grant) {
                token.store(false, Ordering::SeqCst);
                revoked = Some(grant.clone());
                return false;
            }
            true
        });
        revoked
    }

    fn invalidate_removed_grants(&mut self, live_grants: &[AgentGrant]) {
        self.grants.retain(|id, token| {
            let keep = live_grants.iter().any(|g| g.grant_id == *id);
            if !keep {
                token.store(false, Ordering::SeqCst);
            }
            keep
        });
    }
}

impl McpPolicyEngine {
    pub fn open(store: McpPolicyStore) -> Self {
        Self::new(Some(store))
    }

    pub fn in_memory() -> Self {
        Self::new(None)
    }

    fn new(store: Option<McpPolicyStore>) -> Self {
        let policy = McpPolicyState::default();
        let tokens = LeaseTokens::from_state(&policy);
        let (revision_tx, _) = watch::channel(1);
        let ownership = if store.is_some() { Err(PolicyUnavailable::Waiting) } else { Ok(None) };
        Self {
            state: RwLock::new(LivePolicy { policy, ownership }),
            tokens: RwLock::new(tokens),
            store,
            persistence_failed: AtomicBool::new(false),
            revision: AtomicU64::new(1),
            revision_tx,
        }
    }

    pub(super) fn availability(&self) -> Result<(), PolicyUnavailable> {
        self.state.read().ownership.as_ref().map(|_| ()).map_err(|e| *e)
    }

    fn writable(&self) -> Result<MappedRwLockWriteGuard<'_, McpPolicyState>, PolicyError> {
        let state = self.state.write();
        if let Err(error) = state.ownership {
            return Err(error.into());
        }
        Ok(RwLockWriteGuard::map(state, |state| &mut state.policy))
    }

    pub fn revision(&self) -> u64 {
        self.revision.load(Ordering::SeqCst)
    }

    pub fn subscribe(&self) -> watch::Receiver<u64> {
        self.revision_tx.subscribe()
    }

    pub fn snapshot(&self) -> PolicySnapshot {
        let state = self.state.read();
        let guard = &state.policy;
        PolicySnapshot {
            unavailable: state.ownership.as_ref().err().copied(),
            persistence_failed: self.persistence_failed.load(Ordering::SeqCst),
            enabled: guard.enabled,
            emergency_stopped: guard.emergency_stopped,
            revision: self.revision(),
            agents: guard.agents.clone(),
            grants: guard.grants.clone(),
        }
    }

    pub fn is_enabled(&self) -> bool {
        let guard = &self.state.read().policy;
        guard.enabled && !guard.emergency_stopped
    }

    pub fn is_emergency_stopped(&self) -> bool {
        self.state.read().policy.emergency_stopped
    }

    fn save(&self, state: &McpPolicyState) -> Result<(), PolicyError> {
        if let Some(store) = &self.store {
            let result = store.save(state);
            self.persistence_failed
                .store(result.is_err(), Ordering::SeqCst);
            if result.is_err() {
                tracing::error!("Could not persist local MCP policy");
            }
            result?;
        }
        Ok(())
    }

    /// Reconcile before the dispatcher or listener becomes available. The
    /// running file cannot restore stale permissions after an unsuccessful
    /// revoke, even when the filesystem refuses every subsequent write.
    pub(super) fn reconcile_pairings(&self, bindings: &HashMap<String, [u8; 32]>) {
        let Some(store) = &self.store else { return };
        let mut live = self.state.write();
        if !matches!(live.ownership, Err(PolicyUnavailable::Waiting)) {
            return;
        }
        let loaded = store.try_lock().map_err(PolicyError::from).and_then(|lock| {
            lock.map(|file| store.load().map(|policy| (file, policy))).transpose()
        });
        let (file, mut state) = match loaded {
            Ok(None) => return,
            Ok(Some(loaded)) => loaded,
            Err(error) => {
                tracing::error!(%error, "Could not open local MCP policy");
                live.ownership = Err(match error {
                    PolicyError::Json(_) => PolicyUnavailable::Invalid,
                    _ => PolicyUnavailable::Read,
                });
                self.bump();
                return;
            }
        };
        let needs_save = state.enabled || !state.grants.is_empty();
        if !state.clean_shutdown {
            state.enabled = false;
            state.grants.clear();
        } else {
            state.grants.retain(|grant| {
                grant.scope.session_id().is_none()
                    && bindings
                        .get(&grant.host_id)
                        .is_some_and(|binding| Some(*binding) == grant.pairing_binding)
            });
        }
        state.clean_shutdown = false;
        if needs_save && self.save(&state).is_err() {
            state.enabled = false;
            state.grants.clear();
        }
        *self.tokens.write() = LeaseTokens::from_state(&state);
        live.policy = state;
        live.ownership = Ok(Some(file));
        self.bump();
    }

    pub(super) fn save_shutdown_checkpoint(&self) {
        let mut live = self.state.write();
        // Fence late callbacks even if they retain an Arc after shutdown.
        let ownership = std::mem::replace(&mut live.ownership, Err(PolicyUnavailable::Closed));
        let Ok(Some(_lock)) = ownership else { return };
        let state = &mut live.policy;
        if state.enabled
            || !state.grants.is_empty()
            || self.persistence_failed.load(Ordering::SeqCst)
        {
            state.clean_shutdown = true;
            let _ = self.save(state);
        }
        state.enabled = false;
        self.tokens.write().invalidate_service_epoch();
    }

    fn persist_and_bump(&self, guard: &McpPolicyState) -> Result<u64, PolicyError> {
        self.save(guard)?;
        Ok(self.bump())
    }

    fn bump(&self) -> u64 {
        let rev = self.revision.fetch_add(1, Ordering::SeqCst) + 1;
        self.revision_tx.send_replace(rev);
        rev
    }

    /// Commits a protective in-memory policy restriction (disable, emergency
    /// stop, revocation) and bumps the revision FIRST so runtime enforcement is
    /// immediate even if persisting to disk fails.
    fn bump_then_persist(&self, guard: &McpPolicyState) -> Result<u64, PolicyError> {
        let rev = self.bump();
        self.save(guard)?;
        Ok(rev)
    }

    /// Explicitly enables or disables local MCP.
    ///
    /// On enable, if persistence fails, the previous in-memory state (including
    /// any `emergency_stopped` latch) is rolled back cleanly so policy never
    /// reports enabled when activation failed. On disable, the current service
    /// epoch token is permanently invalidated before persisting.
    pub fn set_enabled(&self, enabled: bool) -> Result<u64, PolicyError> {
        let mut guard = self.writable()?;
        if enabled {
            let prev_enabled = guard.enabled;
            let prev_stopped = guard.emergency_stopped;
            guard.enabled = true;
            guard.emergency_stopped = false;
            match self.persist_and_bump(&guard) {
                Ok(rev) => {
                    self.tokens.write().start_new_service_epoch();
                    Ok(rev)
                }
                Err(err) => {
                    guard.enabled = prev_enabled;
                    guard.emergency_stopped = prev_stopped;
                    Err(err)
                }
            }
        } else {
            guard.enabled = false;
            self.tokens.write().invalidate_service_epoch();
            self.bump_then_persist(&guard)
        }
    }

    /// Permanently invalidates the current service epoch token (used on
    /// application shutdown so no queued actions survive service teardown).
    pub fn invalidate_service_epoch(&self) {
        self.tokens.write().invalidate_service_epoch();
    }

    /// One-click emergency stop: permanently invalidates the current service
    /// epoch, latches `emergency_stopped = true`, disables MCP immediately, and
    /// bumps the revision BEFORE persisting so runtime enforcement is guaranteed
    /// even if disk persistence fails.
    pub fn emergency_stop_all(&self) -> Result<u64, PolicyError> {
        let mut guard = self.writable()?;
        guard.enabled = false;
        guard.emergency_stopped = true;
        self.tokens.write().invalidate_service_epoch();
        self.bump_then_persist(&guard)
    }

    pub fn register_agent(
        &self,
        agent_id: impl Into<String>,
        label: impl Into<String>,
    ) -> Result<AgentRegistration, PolicyError> {
        let agent_id = agent_id.into().trim().to_string();
        if agent_id.is_empty() || agent_id.len() > 128 {
            return Err(PolicyError::InvalidAgentId);
        }
        let label = label.into().trim().to_string();
        let label = if label.is_empty() {
            agent_id.clone()
        } else {
            label
        };

        let mut guard = self.writable()?;
        if let Some(existing) = guard.agents.iter_mut().find(|a| a.agent_id == agent_id) {
            let prev_label = existing.label.clone();
            let prev_enabled = existing.enabled;
            existing.label = label;
            existing.enabled = true;
            let cloned = existing.clone();
            if let Err(err) = self.persist_and_bump(&guard) {
                if let Some(existing) = guard.agents.iter_mut().find(|a| a.agent_id == agent_id) {
                    existing.label = prev_label;
                    existing.enabled = prev_enabled;
                }
                return Err(err);
            }
            return Ok(cloned);
        }

        let reg = AgentRegistration {
            agent_id,
            label,
            enabled: true,
            created_at_unix_ms: now_unix_ms(),
        };
        guard.agents.push(reg.clone());
        if let Err(err) = self.persist_and_bump(&guard) {
            guard.agents.pop();
            return Err(err);
        }
        Ok(reg)
    }

    /// Immediately disables and removes an agent along with all of its grants.
    pub fn revoke_agent(&self, agent_id: &str) -> Result<bool, PolicyError> {
        let mut guard = self.writable()?;
        self.tokens.write().revoke_finishing_reads(|g| g.agent_id == agent_id);
        let before_agents = guard.agents.len();
        let before_grants = guard.grants.len();
        guard.agents.retain(|a| a.agent_id != agent_id);
        guard.grants.retain(|g| g.agent_id != agent_id);
        let changed = guard.agents.len() != before_agents || guard.grants.len() != before_grants;
        if changed {
            self.tokens.write().invalidate_removed_grants(&guard.grants);
            self.bump_then_persist(&guard)?;
        }
        Ok(changed)
    }

    /// Adds one narrow grant. Rejects invalid or mismatched scopes.
    pub(super) fn grant(
        &self,
        agent_id: &str,
        host_id: &str,
        action: McpAction,
        scope: GrantScope,
        pairing_binding: [u8; 32],
    ) -> Result<AgentGrant, PolicyError> {
        if host_id.trim().is_empty() {
            return Err(PolicyError::InvalidHostId);
        }
        if !scope.matches_action(action) {
            return Err(PolicyError::InvalidScope { action, scope });
        }
        let mut guard = self.writable()?;
        if !guard
            .agents
            .iter()
            .any(|a| a.agent_id == agent_id && a.enabled)
        {
            return Err(PolicyError::UnknownAgent);
        }
        if let Some(existing) = guard.grants.iter().find(|g| {
            g.agent_id == agent_id
                && g.host_id == host_id
                && g.action == action
                && g.scope == scope
        }) {
            return Ok(existing.clone());
        }
        let grant = AgentGrant {
            pairing_binding: Some(pairing_binding),
            grant_id: Uuid::new_v4().to_string(),
            agent_id: agent_id.to_string(),
            host_id: host_id.to_string(),
            action,
            scope,
            granted_at_unix_ms: now_unix_ms(),
        };
        guard.grants.push(grant.clone());
        match self.persist_and_bump(&guard) {
            Ok(_) => {
                self.tokens
                    .write()
                    .grants
                    .insert(grant.grant_id.clone(), Arc::new(AtomicBool::new(true)));
                Ok(grant)
            }
            Err(err) => {
                guard.grants.pop();
                Err(err)
            }
        }
    }

    /// Revokes one grant by ID.
    pub fn revoke_grant(&self, grant_id: &str) -> Result<Option<AgentGrant>, PolicyError> {
        let mut guard = self.writable()?;
        let Some(pos) = guard.grants.iter().position(|g| g.grant_id == grant_id) else {
            return Ok(self.tokens.write().revoke_finishing_reads(|g| g.grant_id == grant_id));
        };
        let removed = guard.grants.remove(pos);
        self.tokens.write().invalidate_removed_grants(&guard.grants);
        self.bump_then_persist(&guard)?;
        Ok(Some(removed))
    }

    /// Revokes one grant by its exact tuple `(agent_id, host_id, action, scope)`.
    pub fn revoke_exact(
        &self,
        agent_id: &str,
        host_id: &str,
        action: McpAction,
        scope: &GrantScope,
    ) -> Result<bool, PolicyError> {
        let mut guard = self.writable()?;
        let finishing = self.tokens.write().revoke_finishing_reads(|g| {
            g.agent_id == agent_id && g.host_id == host_id && g.action == action && &g.scope == scope
        });
        let before = guard.grants.len();
        guard.grants.retain(|g| {
            !(g.agent_id == agent_id
                && g.host_id == host_id
                && g.action == action
                && &g.scope == scope)
        });
        let changed = guard.grants.len() != before;
        if changed {
            self.tokens.write().invalidate_removed_grants(&guard.grants);
            self.bump_then_persist(&guard)?;
        }
        Ok(changed || finishing.is_some())
    }

    /// Revokes all grants targeting a Host (e.g. when the Host is unpaired or
    /// its pairing identity changes).
    pub fn revoke_host(&self, host_id: &str) -> Result<usize, PolicyError> {
        let mut guard = self.writable()?;
        self.tokens.write().revoke_finishing_reads(|g| g.host_id == host_id);
        let before = guard.grants.len();
        guard.grants.retain(|g| g.host_id != host_id);
        let removed = before - guard.grants.len();
        if removed > 0 {
            self.tokens.write().invalidate_removed_grants(&guard.grants);
            self.bump_then_persist(&guard)?;
        }
        Ok(removed)
    }

    /// Revokes all session-scoped grants when a terminal or window session ends.
    pub fn revoke_session(&self, host_id: &str, session_id: &str) -> Result<usize, PolicyError> {
        self.remove_session(host_id, session_id, false)
    }

    /// Only a matching Host exit may leave previously issued read leases
    /// valid. New authorizations always consult the remaining active grants.
    pub(super) fn remove_session(
        &self,
        host_id: &str,
        session_id: &str,
        natural_exit: bool,
    ) -> Result<usize, PolicyError> {
        let mut guard = self.writable()?;
        let mut tokens = self.tokens.write();
        let target = |g: &AgentGrant| {
            g.host_id == host_id && g.scope.session_id() == Some(session_id)
        };
        tokens.revoke_finishing_reads(|g| !natural_exit && target(g));
        let before = guard.grants.len();
        guard.grants.retain(|g| {
            if !target(g) {
                return true;
            }
            if natural_exit && g.action == McpAction::TerminalRead
                && let Some(token) = tokens.grants.remove(&g.grant_id)
                && Arc::strong_count(&token) > 1
            {
                tokens.finishing_reads.push((g.clone(), Arc::downgrade(&token)));
            }
            false
        });
        let removed = before - guard.grants.len();
        if removed > 0 {
            tokens.invalidate_removed_grants(&guard.grants);
            drop(tokens);
            self.bump_then_persist(&guard)?;
        }
        Ok(removed)
    }

    /// Removes all ephemeral session- and window-session-scoped grants (used on
    /// startup/shutdown so grants tied to sessions from a prior process never
    /// linger after those sessions are gone).
    pub fn purge_ephemeral_session_grants(&self) -> Result<usize, PolicyError> {
        let mut guard = self.writable()?;
        self.tokens.write().revoke_finishing_reads(|_| true);
        let before = guard.grants.len();
        guard.grants.retain(|g| g.scope.session_id().is_none());
        let removed = before - guard.grants.len();
        if removed > 0 {
            self.tokens.write().invalidate_removed_grants(&guard.grants);
            self.bump_then_persist(&guard)?;
        }
        Ok(removed)
    }

    /// Checks whether an agent currently has an exact grant for `(host_id, action, scope)`.
    /// Always fail-closed: disabled MCP, emergency stop, unknown agent, or missing grant
    /// immediately returns `Err(DenialReason)`.
    pub fn authorize(
        &self,
        agent_id: &str,
        host_id: &str,
        action: McpAction,
        scope: &GrantScope,
    ) -> Result<AuthorizationLease, DenialReason> {
        if !scope.matches_action(action) {
            return Err(DenialReason::ScopeMismatch);
        }
        let guard = &self.state.read().policy;
        if guard.emergency_stopped {
            return Err(DenialReason::EmergencyStopped);
        }
        if !guard.enabled {
            return Err(DenialReason::McpDisabled);
        }
        let Some(agent) = guard.agents.iter().find(|a| a.agent_id == agent_id) else {
            return Err(DenialReason::UnknownAgent);
        };
        if !agent.enabled {
            return Err(DenialReason::AgentDisabled);
        }
        let Some(grant) = guard.grants.iter().find(|g| {
            g.agent_id == agent_id
                && g.host_id == host_id
                && g.action == action
                && &g.scope == scope
        }) else {
            return Err(DenialReason::PermissionDenied);
        };
        self.lease_for(grant)
    }

    // Caller holds the policy read lock for the entire authorization snapshot.
    fn lease_for(&self, grant: &AgentGrant) -> Result<AuthorizationLease, DenialReason> {
        let tokens = self.tokens.read();
        let grant_active = tokens
            .grants
            .get(&grant.grant_id)
            .cloned()
            .unwrap_or_else(|| Arc::new(AtomicBool::new(false)));
        let service_active = Arc::clone(&tokens.service_active);
        if !grant_active.load(Ordering::SeqCst) || !service_active.load(Ordering::SeqCst) {
            return Err(DenialReason::Revoked);
        }
        Ok(AuthorizationLease {
            grant_id: grant.grant_id.clone(),
            policy_revision: self.revision(),
            grant_active,
            service_active,
        })
    }

    /// Returns the Host IDs that an agent is explicitly permitted to see for a
    /// host-level query action (`QueryDevices` or `QuerySessions`).
    pub(super) fn authorize_query(
        &self,
        agent_id: &str,
        action: McpAction,
        filter: Option<&str>,
    ) -> Result<(Vec<String>, Vec<AuthorizationLease>), DenialReason> {
        if !matches!(action, McpAction::QueryDevices | McpAction::QuerySessions) {
            return Err(DenialReason::ScopeMismatch);
        }
        let guard = &self.state.read().policy;
        if guard.emergency_stopped {
            return Err(DenialReason::EmergencyStopped);
        }
        if !guard.enabled {
            return Err(DenialReason::McpDisabled);
        }
        let Some(agent) = guard.agents.iter().find(|a| a.agent_id == agent_id) else {
            return Err(DenialReason::UnknownAgent);
        };
        if !agent.enabled {
            return Err(DenialReason::AgentDisabled);
        }
        let mut hosts = Vec::new();
        let mut leases = Vec::new();
        for grant in &guard.grants {
            if grant.agent_id == agent_id
                && grant.action == action
                && grant.scope == GrantScope::Host
                && filter.is_none_or(|host| grant.host_id == host)
            {
                hosts.push(grant.host_id.clone());
                leases.push(self.lease_for(grant)?);
            }
        }
        if hosts.is_empty() {
            return Err(DenialReason::PermissionDenied);
        }
        Ok((hosts, leases))
    }

    /// Returns whether any enabled agent currently holds any grant for a given
    /// `(host_id, session_id)`. Used to stop MCP-owned sessions from resuming
    /// after all grants to them are withdrawn.
    pub fn has_any_session_grant(&self, host_id: &str, session_id: &str) -> bool {
        let guard = &self.state.read().policy;
        if !guard.enabled || guard.emergency_stopped {
            return false;
        }
        guard.grants.iter().any(|g| {
            g.host_id == host_id
                && g.scope.session_id() == Some(session_id)
                && guard
                    .agents
                    .iter()
                    .any(|a| a.agent_id == g.agent_id && a.enabled)
        })
    }
}

pub(crate) fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}
