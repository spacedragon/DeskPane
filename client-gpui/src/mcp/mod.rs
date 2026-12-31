//! Local Model Context Protocol (MCP) service for DeskPane.
//!
//! Off by default, local-only (owner-only Unix domain socket, no network port),
//! default-deny per `(agent, host, session, action)`, with immediate revocation
//! covering in-flight operations, disconnects, and reconnects, redacted audit
//! logging, and a fail-closed P4 single-application boundary.

pub mod activity;
pub mod audit;
pub mod ipc;
pub mod policy;
pub mod protocol;
pub mod remote_app;
pub mod sessions;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use parking_lot::Mutex;

use crate::model::store::ClientStoreData;
use crate::transport::HostTransport;
use crate::transport::client::shared_runtime;

use self::activity::{ActivitySnapshot, ActivityTracker, CancelReason};
use self::audit::{AuditLogger, AuditRecord};
use self::ipc::{RunningLocalServer, default_socket_path, start_local_server};
use self::policy::{
    AgentGrant, AgentRegistration, GrantScope, McpAction, McpPolicyEngine, McpPolicyStore,
    PolicyError, PolicySnapshot,
};
use self::protocol::McpDispatcher;
use self::remote_app::{RemoteAppProvider, UnavailableRemoteAppProvider};
use self::sessions::{DesktopSessionSnapshot, PublicSessionInfo, SessionRegistry};

#[derive(Debug, Clone)]
pub struct McpStatusSnapshot {
    pub policy: PolicySnapshot,
    pub activity: ActivitySnapshot,
    pub sessions: Vec<PublicSessionInfo>,
    pub recent_audit: Vec<AuditRecord>,
    pub socket_path: PathBuf,
    pub listening: bool,
    pub local_ipc_supported: bool,
    pub remote_app_available: bool,
}

/// Top-level facade owned by `AppController` and exercised directly by
/// integration tests.
pub struct McpService {
    pub policy: Arc<McpPolicyEngine>,
    pub audit: Arc<AuditLogger>,
    pub activity: Arc<ActivityTracker>,
    pub sessions: Arc<SessionRegistry>,
    pub remote_apps: Arc<dyn RemoteAppProvider>,
    pub dispatcher: Arc<McpDispatcher>,
    socket_path: PathBuf,
    // Serialize deferred activation with pairing changes, socket binding and shutdown.
    lifecycle: Mutex<()>,
    server: Mutex<Option<RunningLocalServer>>,
}

impl McpService {
    pub fn open_default(
        store_data: &ClientStoreData,
        transport: Arc<dyn HostTransport>,
    ) -> Arc<Self> {
        let policy = Arc::new(McpPolicyEngine::open(McpPolicyStore::open_default()));
        let audit = Arc::new(AuditLogger::open_default());
        let sessions = Arc::new(SessionRegistry::new(
            store_data.client_id.clone(),
            store_data.client_name.clone(),
            Some(transport),
        ));
        let _ = sessions.sync_paired_hosts(store_data);
        let service = Self::with_components(
            policy,
            audit,
            sessions,
            Arc::new(UnavailableRemoteAppProvider),
            default_socket_path(),
        );
        service.resume_listener();
        service
    }

    /// Called by the controller tick. Never wait for the outgoing instance
    /// here: it needs this window's first frame before it can shut down.
    pub fn retry_policy_handoff(&self) {
        if self.policy.availability() != Err(policy::PolicyUnavailable::Waiting) {
            return;
        }
        let _guard = self.lifecycle.lock();
        if self.policy.availability() == Err(policy::PolicyUnavailable::Waiting) {
            self.policy.reconcile_pairings(&self.sessions.pairing_bindings());
            self.resume_listener();
        }
    }

    fn resume_listener(&self) {
        // Only start listening if the user explicitly enabled MCP in an earlier
        // session and has not triggered emergency stop. If the local listener
        // cannot bind (e.g. unsupported platform or socket failure), fail
        // closed so policy matches actual listener state.
        if self.policy.is_enabled() && self.ensure_server_running().is_err() {
            let _ = self.policy.set_enabled(false);
        }
    }

    pub fn with_components(
        policy: Arc<McpPolicyEngine>,
        audit: Arc<AuditLogger>,
        sessions: Arc<SessionRegistry>,
        remote_apps: Arc<dyn RemoteAppProvider>,
        socket_path: PathBuf,
    ) -> Arc<Self> {
        policy.reconcile_pairings(&sessions.pairing_bindings());
        let activity = Arc::new(ActivityTracker::new());
        let dispatcher = Arc::new(McpDispatcher::new(
            Arc::clone(&policy),
            Arc::clone(&audit),
            Arc::clone(&activity),
            Arc::clone(&sessions),
            Arc::clone(&remote_apps),
        ));
        Arc::new(Self {
            policy,
            audit,
            activity,
            sessions,
            remote_apps,
            dispatcher,
            socket_path,
            lifecycle: Mutex::new(()),
            server: Mutex::new(None),
        })
    }

    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    pub const fn local_ipc_supported() -> bool {
        ipc::local_ipc_supported()
    }

    pub fn is_listening(&self) -> bool {
        self.server.lock().is_some()
    }

    fn ensure_server_running(&self) -> std::io::Result<()> {
        if !Self::local_ipc_supported() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "Local MCP requires a Unix socket with peer UID verification",
            ));
        }
        let mut guard = self.server.lock();
        if guard.is_some() {
            return Ok(());
        }
        let running = start_local_server(
            self.socket_path.clone(),
            Arc::clone(&self.dispatcher),
            Arc::clone(&self.activity),
        )?;
        *guard = Some(running);
        Ok(())
    }

    fn stop_server(&self) {
        if let Some(running) = self.server.lock().take() {
            running.stop();
        }
    }

    /// Explicitly turns local MCP on or off.
    ///
    /// On enable: binds the local Unix socket FIRST, then persists/activates
    /// policy; if either fails, rolls back completely so settings and listener
    /// state never diverge (preserving any earlier emergency-stop latch).
    /// On disable: commits in-memory disable, invalidates the service epoch,
    /// stops the socket, cancels in-flight ops, disconnects agents, closes
    /// MCP-owned terminals (preserving user tabs), and surfaces any save error.
    pub fn set_enabled(&self, enabled: bool) -> Result<(), PolicyError> {
        let _guard = self.lifecycle.lock();
        if enabled {
            // Binding may unlink an existing socket. Never touch the owner's
            // listener while waiting for its final checkpoint.
            self.policy.availability()?;
            self.ensure_server_running().map_err(PolicyError::Io)?;
            if let Err(err) = self.policy.set_enabled(true) {
                self.stop_server();
                return Err(err);
            }
            self.audit
                .record_control_event("mcp_enable", None, None, "ok");
            Ok(())
        } else {
            let persist_result = self.policy.set_enabled(false);
            self.teardown_runtime(CancelReason::McpDisabled, "mcp_disabled");
            self.audit
                .record_control_event("mcp_disable", None, None, "ok");
            persist_result.map(|_| ())
        }
    }

    /// One-click Stop All: latches emergency stop, stops the local socket,
    /// cancels every in-flight/queued operation, disconnects every agent,
    /// releases all P4 remote-app held keys, and closes MCP-owned terminals
    /// while leaving the user's own sessions running untouched. Runtime cleanup
    /// always completes even if persisting the policy file fails; any
    /// persistence error is returned so the caller can surface it.
    pub fn emergency_stop_all(&self) -> Result<(), PolicyError> {
        let persist_result = self.policy.emergency_stop_all();
        self.teardown_runtime(CancelReason::EmergencyStop, "emergency_stop");
        self.audit
            .record_control_event("stop_all", None, None, "emergency_stopped");
        persist_result.map(|_| ())
    }

    /// Async variant used by tests and shutdown paths that want to await
    /// remote-app key release deterministically. Runtime cleanup always
    /// completes before any policy persistence error is returned.
    pub async fn emergency_stop_all_async(&self) -> Result<(), PolicyError> {
        let persist_result = self.policy.emergency_stop_all();
        self.stop_server();
        self.activity.cancel_all(CancelReason::EmergencyStop);
        let closed = self.sessions.close_all_mcp_terminals(None);
        for (host_id, sid) in closed {
            let _ = self.policy.revoke_session(&host_id, &sid);
        }
        self.remote_apps
            .release_all_remote_app_inputs("emergency_stop")
            .await;
        self.audit
            .record_control_event("stop_all", None, None, "emergency_stopped");
        persist_result.map(|_| ())
    }

    fn teardown_runtime(&self, reason: CancelReason, release_reason: &'static str) {
        self.stop_server();
        self.activity.cancel_all(reason);
        let closed = self.sessions.close_all_mcp_terminals(None);
        for (host_id, sid) in closed {
            let _ = self.policy.revoke_session(&host_id, &sid);
        }
        self.release_all_remote_inputs_background(release_reason);
    }

    pub fn register_agent(
        &self,
        agent_id: impl Into<String>,
        label: impl Into<String>,
    ) -> Result<AgentRegistration, PolicyError> {
        let reg = self.policy.register_agent(agent_id, label)?;
        self.audit
            .record_control_event("agent_register", None, None, "ok");
        Ok(reg)
    }

    pub fn revoke_agent(&self, agent_id: &str) -> Result<bool, PolicyError> {
        let persist_result = self.policy.revoke_agent(agent_id);
        self.activity
            .cancel_matching(CancelReason::Revoked, |op| op.agent_id == agent_id);
        self.activity.disconnect_agent(agent_id, CancelReason::Revoked);
        self.reap_unauthorized_mcp_terminals();
        self.release_all_remote_inputs_background("agent_revoked");
        if matches!(persist_result, Ok(true)) {
            self.audit
                .record_control_event("agent_revoke", None, None, "revoked");
        }
        persist_result
    }

    pub fn grant(
        &self,
        agent_id: &str,
        host_id: &str,
        action: McpAction,
        scope: GrantScope,
    ) -> Result<AgentGrant, PolicyError> {
        let session_ref = scope.session_id().map(str::to_string);
        let grant = self
            .sessions
            .with_pairing(host_id, |binding| {
                self.policy.grant(agent_id, host_id, action, scope, binding)
            })
            .ok_or(PolicyError::UnverifiedPairing)??;
        self.audit.record_control_event(
            "grant_add",
            Some(host_id),
            session_ref.as_deref(),
            action.as_str(),
        );
        Ok(grant)
    }

    pub fn revoke_grant(&self, grant_id: &str) -> Result<Option<AgentGrant>, PolicyError> {
        let grant_before = self
            .policy
            .snapshot()
            .grants
            .into_iter()
            .find(|g| g.grant_id == grant_id);
        let persist_result = self.policy.revoke_grant(grant_id);
        if let Some(grant) = grant_before.or_else(|| persist_result.as_ref().ok()?.clone()) {
            let grant_agent = grant.agent_id.clone();
            let grant_host = grant.host_id.clone();
            let grant_action = grant.action;
            let grant_session = grant.scope.session_id().map(str::to_string);
            let grant_window = grant.scope.window_id().map(str::to_string);
            self.activity.cancel_matching(CancelReason::Revoked, |op| {
                op.agent_id == grant_agent
                    && op.host_id.as_deref() == Some(grant_host.as_str())
                    && op.action == grant_action
                    && (grant_session.is_none() || op.session_id == grant_session)
                    && (grant_window.is_none() || op.window_id == grant_window)
            });
            if grant_action == McpAction::WindowInput
                && let Some(sid) = grant.scope.session_id()
            {
                let sid = sid.to_string();
                let provider = Arc::clone(&self.remote_apps);
                shared_runtime().spawn(async move {
                    provider.release_window_input(&sid, "grant_revoked").await;
                });
            }
            self.reap_unauthorized_mcp_terminals();
            self.audit.record_control_event(
                "grant_revoke",
                Some(&grant.host_id),
                grant.scope.session_id(),
                grant.action.as_str(),
            );
        }
        persist_result
    }

    /// Closes any MCP-owned terminal that has neither a session-scoped grant
    /// nor an active `TerminalOpen` grant held by its creating agent.
    fn reap_unauthorized_mcp_terminals(&self) {
        let closed = self
            .sessions
            .retain_mcp_terminals(|host_id, session_id, owner_agent| {
                self.policy.has_any_session_grant(host_id, session_id)
                    || owner_agent.is_some_and(|agent_id| {
                        self.policy
                            .authorize(agent_id, host_id, McpAction::TerminalOpen, &GrantScope::Host)
                            .is_ok()
                    })
            });
        for (host_id, sid) in closed {
            let _ = self.policy.revoke_session(&host_id, &sid);
            self.activity.cancel_matching(CancelReason::Revoked, |op| {
                op.host_id.as_deref() == Some(host_id.as_str())
                    && op.session_id.as_deref() == Some(sid.as_str())
            });
        }
    }

    /// Synchronizes paired Hosts and immediately revokes MCP grants, cancels
    /// in-flight operations, and closes MCP terminals for any Host that was
    /// unpaired or re-paired with different credentials.
    pub fn sync_paired_hosts(&self, store_data: &ClientStoreData) {
        let _guard = self.lifecycle.lock();
        let invalidated = self.sessions.update_pairings(store_data, |host_id| {
            if self.policy.revoke_host(host_id).is_err() {
                self.audit.record_control_event(
                    "host_invalidated",
                    Some(host_id),
                    None,
                    "persistence_failed",
                );
            }
            self.activity
                .cancel_matching(CancelReason::HostUnpaired, |op| {
                    op.host_id.as_deref() == Some(host_id)
                });
        });
        for host_id in invalidated {
            self.audit.record_control_event(
                "host_invalidated",
                Some(&host_id),
                None,
                "host_unpaired",
            );
        }
    }

    pub fn set_desktop_session(&self, snapshot: Option<DesktopSessionSnapshot>) {
        self.sessions.set_desktop_session(snapshot);
    }

    pub fn notify_terminal_closed(&self, host_id: &str, session_id: &str) {
        let _ = self.policy.revoke_session(host_id, session_id);
        self.activity.cancel_matching(CancelReason::SessionClosed, |op| {
            op.host_id.as_deref() == Some(host_id)
                && op.session_id.as_deref() == Some(session_id)
                && op.action != McpAction::TerminalClose
        });
    }

    /// Called on application exit to tear down the socket, permanently
    /// invalidate the current service epoch, close MCP-owned shells, and purge
    /// ephemeral session-scoped grants.
    pub fn shutdown(&self) {
        let _guard = self.lifecycle.lock();
        self.policy.invalidate_service_epoch();
        self.stop_server();
        self.activity.cancel_all(CancelReason::McpDisabled);
        self.sessions.close_all_mcp_terminals(None);
        let _ = self.policy.purge_ephemeral_session_grants();
        self.policy.save_shutdown_checkpoint();
    }

    pub fn status_snapshot(&self) -> McpStatusSnapshot {
        McpStatusSnapshot {
            policy: self.policy.snapshot(),
            activity: self.activity.snapshot(),
            sessions: self.sessions.list_all_terminal_sessions_for_ui(),
            recent_audit: self.audit.recent(25),
            socket_path: self.socket_path.clone(),
            listening: self.is_listening(),
            local_ipc_supported: Self::local_ipc_supported(),
            remote_app_available: self.remote_apps.is_available(),
        }
    }

    fn release_all_remote_inputs_background(&self, reason: &'static str) {
        let provider = Arc::clone(&self.remote_apps);
        shared_runtime().spawn(async move {
            provider.release_all_remote_app_inputs(reason).await;
        });
    }
}
