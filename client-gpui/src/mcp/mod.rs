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
        // Only start listening if the user explicitly enabled MCP in an earlier
        // session and has not triggered emergency stop.
        if service.policy.is_enabled() {
            let _ = service.ensure_server_running();
        }
        service
    }

    pub fn with_components(
        policy: Arc<McpPolicyEngine>,
        audit: Arc<AuditLogger>,
        sessions: Arc<SessionRegistry>,
        remote_apps: Arc<dyn RemoteAppProvider>,
        socket_path: PathBuf,
    ) -> Arc<Self> {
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
            server: Mutex::new(None),
        })
    }

    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    pub fn is_listening(&self) -> bool {
        self.server.lock().is_some()
    }

    fn ensure_server_running(&self) -> std::io::Result<()> {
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

    /// Explicitly turns local MCP on or off. Disabling immediately stops the
    /// Unix socket listener, cancels all in-flight operations, disconnects
    /// local agents, releases any P4 remote-app inputs, and closes MCP-owned
    /// terminal sessions (without closing user terminal tabs).
    pub fn set_enabled(&self, enabled: bool) -> Result<(), PolicyError> {
        self.policy.set_enabled(enabled)?;
        if enabled {
            if let Err(err) = self.ensure_server_running() {
                // Fail-closed: if the local socket cannot bind, keep MCP off.
                let _ = self.policy.set_enabled(false);
                return Err(PolicyError::Io(err));
            }
            self.audit
                .record_control_event("mcp_enable", None, None, "ok");
        } else {
            self.stop_server();
            self.activity.cancel_all(CancelReason::McpDisabled);
            let closed = self.sessions.close_all_mcp_terminals(None);
            for (host_id, sid) in closed {
                let _ = self.policy.revoke_session(&host_id, &sid);
            }
            self.release_all_remote_inputs_background("mcp_disabled");
            self.audit
                .record_control_event("mcp_disable", None, None, "ok");
        }
        Ok(())
    }

    /// One-click Stop All: latches emergency stop, stops the local socket,
    /// cancels every in-flight/queued operation, disconnects every agent,
    /// releases all P4 remote-app held keys, and closes MCP-owned terminals
    /// while leaving the user's own sessions running untouched.
    pub fn emergency_stop_all(&self) -> Result<(), PolicyError> {
        self.policy.emergency_stop_all()?;
        self.stop_server();
        self.activity.cancel_all(CancelReason::EmergencyStop);
        let closed = self.sessions.close_all_mcp_terminals(None);
        for (host_id, sid) in closed {
            let _ = self.policy.revoke_session(&host_id, &sid);
        }
        self.release_all_remote_inputs_background("emergency_stop");
        self.audit
            .record_control_event("stop_all", None, None, "emergency_stopped");
        Ok(())
    }

    /// Async variant used by tests and shutdown paths that want to await
    /// remote-app key release deterministically.
    pub async fn emergency_stop_all_async(&self) -> Result<(), PolicyError> {
        self.policy.emergency_stop_all()?;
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
        Ok(())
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
        let changed = self.policy.revoke_agent(agent_id)?;
        self.activity
            .cancel_matching(CancelReason::Revoked, |op| op.agent_id == agent_id);
        self.activity.disconnect_agent(agent_id, CancelReason::Revoked);
        // Close any MCP-owned terminal that no remaining enabled agent has permission for.
        self.sessions.retain_mcp_terminals(|host_id, session_id| {
            self.policy.has_any_session_grant(host_id, session_id)
                || self.policy.snapshot().grants.iter().any(|g| {
                    g.host_id == host_id
                        && g.action == McpAction::TerminalOpen
                        && g.scope == GrantScope::Host
                })
        });
        self.release_all_remote_inputs_background("agent_revoked");
        if changed {
            self.audit
                .record_control_event("agent_revoke", None, None, "revoked");
        }
        Ok(changed)
    }

    pub fn grant(
        &self,
        agent_id: &str,
        host_id: &str,
        action: McpAction,
        scope: GrantScope,
    ) -> Result<AgentGrant, PolicyError> {
        let session_ref = scope.session_id().map(str::to_string);
        let grant = self.policy.grant(agent_id, host_id, action, scope)?;
        self.audit.record_control_event(
            "grant_add",
            Some(host_id),
            session_ref.as_deref(),
            action.as_str(),
        );
        Ok(grant)
    }

    pub fn revoke_grant(&self, grant_id: &str) -> Result<Option<AgentGrant>, PolicyError> {
        let removed = self.policy.revoke_grant(grant_id)?;
        if let Some(grant) = &removed {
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
            self.audit.record_control_event(
                "grant_revoke",
                Some(&grant.host_id),
                grant.scope.session_id(),
                grant.action.as_str(),
            );
        }
        Ok(removed)
    }

    /// Synchronizes paired Hosts and immediately revokes MCP grants, cancels
    /// in-flight operations, and closes MCP terminals for any Host that was
    /// unpaired or re-paired with different credentials.
    pub fn sync_paired_hosts(&self, store_data: &ClientStoreData) {
        let invalidated = self.sessions.sync_paired_hosts(store_data);
        for host_id in invalidated {
            let _ = self.policy.revoke_host(&host_id);
            self.activity.cancel_matching(CancelReason::HostUnpaired, |op| {
                op.host_id.as_deref() == Some(host_id.as_str())
            });
            self.sessions.close_all_mcp_terminals(Some(&host_id));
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
        });
    }

    /// Called on application exit to tear down the socket and MCP-owned shells.
    pub fn shutdown(&self) {
        self.stop_server();
        self.activity.cancel_all(CancelReason::McpDisabled);
        self.sessions.close_all_mcp_terminals(None);
    }

    pub fn status_snapshot(&self) -> McpStatusSnapshot {
        McpStatusSnapshot {
            policy: self.policy.snapshot(),
            activity: self.activity.snapshot(),
            sessions: self.sessions.list_all_terminal_sessions_for_ui(),
            recent_audit: self.audit.recent(25),
            socket_path: self.socket_path.clone(),
            listening: self.is_listening(),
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
