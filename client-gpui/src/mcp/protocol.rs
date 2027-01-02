//! Standard MCP JSON-RPC 2.0 dispatcher enforcing default-deny authorization,
//! immediate in-flight revocation cancellation, P4 target validation, and
//! redacted audit logging on every tool call.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::activity::{ActivityTracker, CancelReason, CancellationHandle};
use super::audit::{AuditLogger, AuditOutcome};
use super::policy::{AuthorizationLease, DenialReason, GrantScope, McpAction, McpPolicyEngine};
use super::remote_app::{
    MouseButton, RemoteAppError, RemoteAppProvider, WindowKeyEvent, WindowMouseEvent,
};
use super::sessions::{EndedCallback, ResumeGate, SessionKind, SessionRegistry, TerminalOpError};
use crate::transport::OutboundGuard;

pub const MCP_PROTOCOL_VERSION: &str = "2024-11-05";

/// Connection- and request-level metadata used for scoped cancellation and
/// per-request exactly-once audit completion tracking.
#[derive(Clone, Default)]
pub struct RequestContext {
    pub connection_id: Option<u64>,
    pub request_id: Option<Value>,
    pub pre_cancel: Option<CancellationHandle>,
    audited: Arc<AtomicBool>,
}

impl RequestContext {
    pub fn new(
        connection_id: Option<u64>,
        request_id: Option<Value>,
        pre_cancel: Option<CancellationHandle>,
    ) -> Self {
        Self {
            connection_id,
            request_id,
            pre_cancel,
            audited: Arc::new(AtomicBool::new(false)),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct JsonRpcRequest {
    #[serde(default)]
    pub jsonrpc: Option<String>,
    #[serde(default)]
    pub id: Option<Value>,
    pub method: String,
    #[serde(default)]
    pub params: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JsonRpcResponse {
    pub jsonrpc: String,
    pub id: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<JsonRpcError>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JsonRpcError {
    pub code: i64,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

impl JsonRpcResponse {
    fn ok(id: Value, result: Value) -> Self {
        Self {
            jsonrpc: "2.0".to_string(),
            id,
            result: Some(result),
            error: None,
        }
    }

    fn err(id: Value, code: i64, message: impl Into<String>, data: Option<Value>) -> Self {
        Self {
            jsonrpc: "2.0".to_string(),
            id,
            result: None,
            error: Some(JsonRpcError {
                code,
                message: message.into(),
                data,
            }),
        }
    }
}

pub struct McpDispatcher {
    policy: Arc<McpPolicyEngine>,
    audit: Arc<AuditLogger>,
    activity: Arc<ActivityTracker>,
    sessions: Arc<SessionRegistry>,
    remote_apps: Arc<dyn RemoteAppProvider>,
    #[cfg(test)]
    before_list_return: parking_lot::Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl McpDispatcher {
    pub fn new(
        policy: Arc<McpPolicyEngine>,
        audit: Arc<AuditLogger>,
        activity: Arc<ActivityTracker>,
        sessions: Arc<SessionRegistry>,
        remote_apps: Arc<dyn RemoteAppProvider>,
    ) -> Self {
        Self {
            policy,
            audit,
            activity,
            sessions,
            remote_apps,
            #[cfg(test)]
            before_list_return: parking_lot::Mutex::new(None),
        }
    }

    pub fn record_parse_error(&self, agent_id: Option<&str>) {
        self.audit.record_agent_action(
            agent_id,
            None,
            None,
            "parse_error",
            AuditOutcome::Error,
            "parse_error",
        );
    }

    pub fn tool_definitions(&self) -> Vec<Value> {
        let p4_note = if self.remote_apps.is_available() {
            "Requires explicit single-application authorization; never falls back to full desktop."
        } else {
            "Requires explicit single-application authorization. Remote single-application backend is not yet connected on this client (depends on P3 single-app client integration)."
        };

        vec![
            json!({
                "name": "list_devices",
                "description": "List paired DeskPane Hosts authorized for query by this agent. Never returns credentials or raw addresses.",
                "inputSchema": {
                    "type": "object",
                    "properties": {},
                    "additionalProperties": false
                }
            }),
            json!({
                "name": "list_sessions",
                "description": "List active DeskPane sessions on Hosts authorized for session queries by this agent.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "host_id": { "type": "string", "description": "Optional Host ID filter." }
                    },
                    "additionalProperties": false
                }
            }),
            json!({
                "name": "terminal_open",
                "description": "Open a new independent remote terminal session on an authorized paired Host, reusing DeskPane's terminal transport. Opening a terminal does not automatically grant read, write, or close permissions.",
                "inputSchema": {
                    "type": "object",
                    "required": ["host_id"],
                    "properties": {
                        "host_id": { "type": "string" },
                        "cols": { "type": "integer", "minimum": 20, "maximum": 500 },
                        "rows": { "type": "integer", "minimum": 5, "maximum": 200 }
                    },
                    "additionalProperties": false
                }
            }),
            json!({
                "name": "terminal_read",
                "description": "Read visible screen text and recent output from one specifically authorized independent terminal session.",
                "inputSchema": {
                    "type": "object",
                    "required": ["host_id", "session_id"],
                    "properties": {
                        "host_id": { "type": "string" },
                        "session_id": { "type": "string" },
                        "after_seq": { "type": "integer", "minimum": 0 },
                        "wait_ms": { "type": "integer", "minimum": 0, "maximum": 10000 }
                    },
                    "additionalProperties": false
                }
            }),
            json!({
                "name": "terminal_write",
                "description": "Send input text or resize one specifically authorized independent terminal session. Never writes while disconnected or to other tabs.",
                "inputSchema": {
                    "type": "object",
                    "required": ["host_id", "session_id"],
                    "properties": {
                        "host_id": { "type": "string" },
                        "session_id": { "type": "string" },
                        "text": { "type": "string" },
                        "press_enter": { "type": "boolean" },
                        "resize": {
                            "type": "object",
                            "required": ["cols", "rows"],
                            "properties": {
                                "cols": { "type": "integer", "minimum": 20, "maximum": 500 },
                                "rows": { "type": "integer", "minimum": 5, "maximum": 200 }
                            }
                        }
                    },
                    "additionalProperties": false
                }
            }),
            json!({
                "name": "terminal_close",
                "description": "Close one specifically authorized independent terminal session and end its remote shell.",
                "inputSchema": {
                    "type": "object",
                    "required": ["host_id", "session_id"],
                    "properties": {
                        "host_id": { "type": "string" },
                        "session_id": { "type": "string" }
                    },
                    "additionalProperties": false
                }
            }),
            json!({
                "name": "list_apps",
                "description": format!("List remote applications and open windows on an authorized Host. {p4_note}"),
                "inputSchema": {
                    "type": "object",
                    "required": ["host_id"],
                    "properties": {
                        "host_id": { "type": "string" }
                    },
                    "additionalProperties": false
                }
            }),
            json!({
                "name": "launch_app",
                "description": format!("Launch one authorized remote application on a Host. {p4_note}"),
                "inputSchema": {
                    "type": "object",
                    "required": ["host_id", "app_id"],
                    "properties": {
                        "host_id": { "type": "string" },
                        "app_id": { "type": "string" }
                    },
                    "additionalProperties": false
                }
            }),
            json!({
                "name": "attach_window",
                "description": format!("Attach one authorized remote application window on a Host. {p4_note}"),
                "inputSchema": {
                    "type": "object",
                    "required": ["host_id", "window_id"],
                    "properties": {
                        "host_id": { "type": "string" },
                        "window_id": { "type": "string" }
                    },
                    "additionalProperties": false
                }
            }),
            json!({
                "name": "capture_window",
                "description": format!("Capture a screenshot of one specifically authorized remote application window. Never implies keyboard or mouse permission. {p4_note}"),
                "inputSchema": {
                    "type": "object",
                    "required": ["host_id", "session_id", "window_id"],
                    "properties": {
                        "host_id": { "type": "string" },
                        "session_id": { "type": "string" },
                        "window_id": { "type": "string" }
                    },
                    "additionalProperties": false
                }
            }),
            json!({
                "name": "mouse_click",
                "description": format!("Send a mouse click to one specifically authorized remote application window matching target_generation. Refused if focus changed. {p4_note}"),
                "inputSchema": {
                    "type": "object",
                    "required": ["host_id", "session_id", "window_id", "target_generation", "x", "y"],
                    "properties": {
                        "host_id": { "type": "string" },
                        "session_id": { "type": "string" },
                        "window_id": { "type": "string" },
                        "target_generation": { "type": "integer", "minimum": 1 },
                        "x": { "type": "integer" },
                        "y": { "type": "integer" },
                        "button": { "type": "string", "enum": ["left", "right", "middle"] },
                        "double_click": { "type": "boolean" }
                    },
                    "additionalProperties": false
                }
            }),
            json!({
                "name": "key_press",
                "description": format!("Send a key event to one specifically authorized remote application window matching target_generation. Refused if focus changed. {p4_note}"),
                "inputSchema": {
                    "type": "object",
                    "required": ["host_id", "session_id", "window_id", "target_generation", "key"],
                    "properties": {
                        "host_id": { "type": "string" },
                        "session_id": { "type": "string" },
                        "window_id": { "type": "string" },
                        "target_generation": { "type": "integer", "minimum": 1 },
                        "key": { "type": "string" },
                        "pressed": { "type": "boolean" },
                        "repeat": { "type": "boolean" }
                    },
                    "additionalProperties": false
                }
            }),
        ]
    }

    /// Dispatches one JSON-RPC 2.0 request for a bound local `agent_id`.
    /// Returns `None` for notifications (no `id`).
    pub async fn handle_request(
        &self,
        agent_id: Option<&str>,
        request: JsonRpcRequest,
    ) -> Option<JsonRpcResponse> {
        self.handle_request_with_context(agent_id, None, None, request)
            .await
    }

    pub async fn handle_request_with_context(
        &self,
        agent_id: Option<&str>,
        connection_id: Option<u64>,
        pre_cancel: Option<CancellationHandle>,
        request: JsonRpcRequest,
    ) -> Option<JsonRpcResponse> {
        if request.method == "notifications/cancelled" {
            if let Some(target_id) = request.params.get("requestId") {
                self.activity.cancel_request(
                    connection_id,
                    target_id,
                    CancelReason::ClientCancelled,
                );
            }
            self.audit.record_agent_action(
                agent_id,
                None,
                None,
                "notifications/cancelled",
                AuditOutcome::Control,
                "client_cancelled",
            );
            return None;
        }
        if request.method == "notifications/initialized" && request.id.is_none() {
            return None;
        }

        let id = request.id?;
        match request.method.as_str() {
            "initialize" => {
                if !self.policy.is_enabled() {
                    let reason = if self.policy.is_emergency_stopped() {
                        DenialReason::EmergencyStopped
                    } else {
                        DenialReason::McpDisabled
                    };
                    self.audit.record_agent_action(
                        agent_id,
                        None,
                        None,
                        "initialize",
                        AuditOutcome::Denied,
                        reason.reason_code(),
                    );
                    return Some(JsonRpcResponse::err(
                        id,
                        -32001,
                        reason.message(),
                        Some(json!({ "reasonCode": reason.reason_code() })),
                    ));
                }
                self.audit.record_agent_action(
                    agent_id,
                    None,
                    None,
                    "initialize",
                    AuditOutcome::Allowed,
                    "ok",
                );
                Some(JsonRpcResponse::ok(
                    id,
                    json!({
                        "protocolVersion": MCP_PROTOCOL_VERSION,
                        "capabilities": {
                            "tools": { "listChanged": false }
                        },
                        "serverInfo": {
                            "name": "deskpane-local-mcp",
                            "version": deskpane_host::VERSION
                        }
                    }),
                ))
            }
            "ping" => {
                self.audit.record_agent_action(
                    agent_id,
                    None,
                    None,
                    "ping",
                    AuditOutcome::Allowed,
                    "ok",
                );
                Some(JsonRpcResponse::ok(id, json!({})))
            }
            "tools/list" => {
                if !self.policy.is_enabled() {
                    let reason = if self.policy.is_emergency_stopped() {
                        DenialReason::EmergencyStopped
                    } else {
                        DenialReason::McpDisabled
                    };
                    self.audit.record_agent_action(
                        agent_id,
                        None,
                        None,
                        "tools/list",
                        AuditOutcome::Denied,
                        reason.reason_code(),
                    );
                    return Some(JsonRpcResponse::err(
                        id,
                        -32001,
                        reason.message(),
                        Some(json!({ "reasonCode": reason.reason_code() })),
                    ));
                }
                self.audit.record_agent_action(
                    agent_id,
                    None,
                    None,
                    "tools/list",
                    AuditOutcome::Allowed,
                    "ok",
                );
                Some(JsonRpcResponse::ok(
                    id,
                    json!({ "tools": self.tool_definitions() }),
                ))
            }
            "tools/call" => {
                let Some(tool_name) = request.params.get("name").and_then(Value::as_str) else {
                    self.audit.record_agent_action(
                        agent_id,
                        None,
                        None,
                        "tools/call",
                        AuditOutcome::Error,
                        "invalid_arguments",
                    );
                    return Some(JsonRpcResponse::err(
                        id,
                        -32602,
                        "Missing required tool name",
                        None,
                    ));
                };
                let args = request
                    .params
                    .get("arguments")
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                let ctx = RequestContext::new(connection_id, Some(id.clone()), pre_cancel);
                let result = self.call_tool_with_context(agent_id, tool_name, args, ctx).await;
                Some(JsonRpcResponse::ok(id, result))
            }
            _ => {
                self.audit.record_agent_action(
                    agent_id,
                    None,
                    None,
                    "unknown_method",
                    AuditOutcome::Denied,
                    "method_not_found",
                );
                Some(JsonRpcResponse::err(
                    id,
                    -32601,
                    "Method not found",
                    None,
                ))
            }
        }
    }

    pub async fn call_tool(&self, agent_id: Option<&str>, tool_name: &str, args: Value) -> Value {
        self.call_tool_with_context(agent_id, tool_name, args, RequestContext::default())
            .await
    }

    pub async fn call_tool_with_context(
        &self,
        agent_id: Option<&str>,
        tool_name: &str,
        args: Value,
        ctx: RequestContext,
    ) -> Value {
        let Some(agent_id) = agent_id.map(str::trim).filter(|s| !s.is_empty()) else {
            self.audit.record_agent_action(
                None,
                None,
                None,
                static_tool_name(tool_name),
                AuditOutcome::Denied,
                DenialReason::UnknownAgent.reason_code(),
            );
            return tool_error(
                DenialReason::UnknownAgent.reason_code(),
                DenialReason::UnknownAgent.message(),
            );
        };

        let host_hint = args
            .get("host_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let session_hint = args
            .get("session_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);

        // If the request was already cancelled in receive order before dispatch
        // began, abort immediately without running the tool.
        if let Some(reason) = ctx.pre_cancel.as_ref().and_then(CancellationHandle::reason) {
            self.record_tool_audit(
                &ctx,
                Some(agent_id),
                host_hint.as_deref(),
                session_hint.as_deref(),
                static_tool_name(tool_name),
                AuditOutcome::Cancelled,
                reason.reason_code(),
            );
            return tool_error(reason.reason_code(), reason.message());
        }

        let response = match tool_name {
            "list_devices" => self.tool_list_devices(agent_id, &ctx).await,
            "list_sessions" => self.tool_list_sessions(agent_id, args, &ctx).await,
            "terminal_open" => self.tool_terminal_open(agent_id, args, &ctx).await,
            "terminal_read" => self.tool_terminal_read(agent_id, args, &ctx).await,
            "terminal_write" => self.tool_terminal_write(agent_id, args, &ctx).await,
            "terminal_close" => self.tool_terminal_close(agent_id, args, &ctx).await,
            "list_apps" => self.tool_list_apps(agent_id, args, &ctx).await,
            "launch_app" => self.tool_launch_app(agent_id, args, &ctx).await,
            "attach_window" => self.tool_attach_window(agent_id, args, &ctx).await,
            "capture_window" => self.tool_capture_window(agent_id, args, &ctx).await,
            "mouse_click" => self.tool_mouse_click(agent_id, args, &ctx).await,
            "key_press" => self.tool_key_press(agent_id, args, &ctx).await,
            _ => {
                self.record_tool_audit(
                    &ctx,
                    Some(agent_id),
                    None,
                    None,
                    "unknown_tool",
                    AuditOutcome::Denied,
                    "unknown_tool",
                );
                tool_error("unknown_tool", "Unknown MCP tool")
            }
        };

        // Per-request exactly-once completion tracking: concurrent calls can
        // never mask a missing audit outcome (for example `invalid_arguments`).
        if !ctx.audited.load(Ordering::SeqCst) {
            let outcome = if response
                .get("isError")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                AuditOutcome::Error
            } else {
                AuditOutcome::Allowed
            };
            let code = match response
                .get("structuredContent")
                .and_then(|v| v.get("reasonCode"))
                .and_then(Value::as_str)
            {
                Some("invalid_arguments") => "invalid_arguments",
                Some("unknown_tool") => "unknown_tool",
                Some("host_not_paired") => "host_not_paired",
                _ if outcome == AuditOutcome::Allowed => "ok",
                _ => "tool_error",
            };
            self.record_tool_audit(
                &ctx,
                Some(agent_id),
                host_hint.as_deref(),
                session_hint.as_deref(),
                static_tool_name(tool_name),
                outcome,
                code,
            );
        }

        response
    }

    #[allow(clippy::too_many_arguments)]
    fn record_tool_audit(
        &self,
        ctx: &RequestContext,
        agent_id: Option<&str>,
        host_id: Option<&str>,
        session_id: Option<&str>,
        action: &'static str,
        outcome: AuditOutcome,
        reason_code: &'static str,
    ) {
        if !ctx.audited.swap(true, Ordering::SeqCst) {
            self.audit.record_agent_action(
                agent_id,
                host_id,
                session_id,
                action,
                outcome,
                reason_code,
            );
        }
    }

    /// Binds an outbound guard permanently to the original grant instance and
    /// service epoch: once revoked, stopped, disabled, or shut down, it stays
    /// `false` forever even if a new grant is added or MCP is re-enabled.
    fn make_outbound_guard(
        lease: AuthorizationLease,
        cancel: CancellationHandle,
    ) -> OutboundGuard {
        Arc::new(move || lease.is_still_valid() && !cancel.is_cancelled())
    }

    async fn tool_list_devices(&self, agent_id: &str, ctx: &RequestContext) -> Value {
        self.list_authorized(agent_id, McpAction::QueryDevices, None, ctx)
    }

    async fn tool_list_sessions(&self, agent_id: &str, args: Value, ctx: &RequestContext) -> Value {
        let filter = args
            .get("host_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|host| !host.is_empty());
        self.list_authorized(agent_id, McpAction::QuerySessions, filter, ctx)
    }

    fn list_authorized(
        &self,
        agent_id: &str,
        action: McpAction,
        filter: Option<&str>,
        ctx: &RequestContext,
    ) -> Value {
        let (allowed_hosts, leases) = match self.policy.authorize_query(agent_id, action, filter) {
            Ok(query) => query,
            Err(reason) => {
                self.record_tool_audit(
                    ctx,
                    Some(agent_id),
                    filter,
                    None,
                    action.as_str(),
                    AuditOutcome::Denied,
                    reason.reason_code(),
                );
                return tool_error(reason.reason_code(), reason.message());
            }
        };
        let guard = self.activity.begin_operation_scoped(
            ctx.connection_id,
            ctx.request_id.clone(),
            ctx.pre_cancel.clone(),
            agent_id,
            filter.map(str::to_owned),
            None,
            None,
            action,
        );
        if let Some(reason) = guard.cancel_reason() {
            return self.audit_cancel(ctx, agent_id, filter, None, action, reason);
        }
        let result = if action == McpAction::QueryDevices {
            tool_ok(json!({ "devices": self.sessions.list_public_devices(&allowed_hosts) }))
        } else {
            tool_ok(json!({ "sessions": self.collect_sessions(&allowed_hosts) }))
        };
        #[cfg(test)]
        if let Some(change) = self.before_list_return.lock().take() {
            change();
        }
        // A replacement invalidates its original grant before publication.
        // Regranting the same Host ID cannot revive a stale list response.
        let cancelled = guard
            .cancel_reason()
            .or_else(|| ctx.pre_cancel.as_ref().and_then(CancellationHandle::reason))
            .or_else(|| {
                leases
                    .iter()
                    .any(|lease| !lease.is_still_valid())
                    .then_some(CancelReason::Revoked)
            });
        if let Some(reason) = cancelled {
            return self.audit_cancel(ctx, agent_id, filter, None, action, reason);
        }
        self.record_tool_audit(
            ctx,
            Some(agent_id),
            filter,
            None,
            action.as_str(),
            AuditOutcome::Allowed,
            "ok",
        );
        result
    }

    fn collect_sessions(
        &self,
        allowed_hosts: &[String],
    ) -> Vec<super::sessions::PublicSessionInfo> {
        let mut sessions = self.sessions.list_public_sessions(allowed_hosts);
        if self.remote_apps.is_available() {
            for app_session in self.remote_apps.list_remote_app_sessions() {
                if allowed_hosts.contains(&app_session.host_id) {
                    sessions.push(super::sessions::PublicSessionInfo {
                        session_id: app_session.session_id,
                        host_id: app_session.host_id,
                        kind: SessionKind::SingleApp,
                        owner: None,
                        status: if app_session.focused {
                            "focused".to_string()
                        } else {
                            "attached".to_string()
                        },
                        cols: None,
                        rows: None,
                        output_seq: None,
                        connection_generation: Some(app_session.target_generation),
                    });
                }
            }
        }
        sessions
    }

    async fn tool_terminal_open(&self, agent_id: &str, args: Value, ctx: &RequestContext) -> Value {
        let Some(host_id) = required_str(&args, "host_id") else {
            return tool_error("invalid_arguments", "Missing required host_id");
        };
        let cols = args.get("cols").and_then(Value::as_u64).map(|v| v as u16);
        let rows = args.get("rows").and_then(Value::as_u64).map(|v| v as u16);

        if let Err(reason) =
            self.policy
                .authorize(agent_id, &host_id, McpAction::TerminalOpen, &GrantScope::Host)
        {
            self.record_tool_audit(ctx, 
                Some(agent_id),
                Some(&host_id),
                None,
                McpAction::TerminalOpen.as_str(),
                AuditOutcome::Denied,
                reason.reason_code(),
            );
            return tool_error(reason.reason_code(), reason.message());
        }

        if !self.sessions.is_host_paired(&host_id) {
            self.record_tool_audit(ctx, 
                Some(agent_id),
                Some(&host_id),
                None,
                McpAction::TerminalOpen.as_str(),
                AuditOutcome::Denied,
                DenialReason::HostNotPaired.reason_code(),
            );
            return tool_error(
                DenialReason::HostNotPaired.reason_code(),
                DenialReason::HostNotPaired.message(),
            );
        }

        let guard = self.activity.begin_operation_scoped(
            ctx.connection_id,
            ctx.request_id.clone(),
            ctx.pre_cancel.clone(),
            agent_id,
            Some(host_id.clone()),
            None,
            None,
            McpAction::TerminalOpen,
        );

        let policy_for_resume = Arc::clone(&self.policy);
        let agent_for_resume = agent_id.to_string();
        let resume_gate: ResumeGate = Arc::new(move |h: &str, s: &str| {
            policy_for_resume.is_enabled()
                && (policy_for_resume.has_any_session_grant(h, s)
                    || policy_for_resume
                        .authorize(&agent_for_resume, h, McpAction::TerminalOpen, &GrantScope::Host)
                        .is_ok())
        });

        let policy_for_end = Arc::clone(&self.policy);
        let activity_for_end = Arc::clone(&self.activity);
        let on_ended: EndedCallback = Arc::new(move |h: &str, s: &str, natural_exit| {
            let _ = policy_for_end.remove_session(h, s, natural_exit);
            activity_for_end.cancel_matching(CancelReason::SessionClosed, |op| {
                op.host_id.as_deref() == Some(h)
                    && op.session_id.as_deref() == Some(s)
                    && op.action != McpAction::TerminalClose
                    && !(natural_exit && op.action == McpAction::TerminalRead)
            });
        });

        match self
            .sessions
            .open_mcp_terminal(
                agent_id.to_string(),
                &host_id,
                cols,
                rows,
                resume_gate,
                on_ended,
                guard.cancellation(),
            )
            .await
        {
            Ok(session) => {
                // Re-check authorization after dialing in case revocation raced with connect.
                if let Err(reason) = self.policy.authorize(
                    agent_id,
                    &host_id,
                    McpAction::TerminalOpen,
                    &GrantScope::Host,
                ) {
                    let mut force_cancel = guard.cancellation();
                    let _ = self
                        .sessions
                        .close_terminal(
                            &host_id,
                            &session.session_id,
                            Arc::new(|| true),
                            &mut force_cancel,
                        )
                        .await;
                    self.record_tool_audit(
                        ctx,
                        Some(agent_id),
                        Some(&host_id),
                        Some(&session.session_id),
                        McpAction::TerminalOpen.as_str(),
                        AuditOutcome::Cancelled,
                        reason.reason_code(),
                    );
                    return tool_error(reason.reason_code(), reason.message());
                }
                self.record_tool_audit(ctx, 
                    Some(agent_id),
                    Some(&host_id),
                    Some(&session.session_id),
                    McpAction::TerminalOpen.as_str(),
                    AuditOutcome::Allowed,
                    "ok",
                );
                tool_ok(json!({ "session": session }))
            }
            Err(err) => self.audit_terminal_error(ctx, 
                agent_id,
                &host_id,
                None,
                McpAction::TerminalOpen,
                err,
            ),
        }
    }

    async fn tool_terminal_read(&self, agent_id: &str, args: Value, ctx: &RequestContext) -> Value {
        let Some(host_id) = required_str(&args, "host_id") else {
            return tool_error("invalid_arguments", "Missing required host_id");
        };
        let Some(session_id) = required_str(&args, "session_id") else {
            return tool_error("invalid_arguments", "Missing required session_id");
        };
        let after_seq = args.get("after_seq").and_then(Value::as_u64);
        let wait_ms = args.get("wait_ms").and_then(Value::as_u64).unwrap_or(0);

        let scope = GrantScope::Session {
            session_id: session_id.clone(),
        };
        let lease = match self.policy.authorize(agent_id, &host_id, McpAction::TerminalRead, &scope) {
            Ok(lease) => lease,
            Err(reason) => {
                self.record_tool_audit(
                    ctx,
                    Some(agent_id),
                    Some(&host_id),
                    Some(&session_id),
                    McpAction::TerminalRead.as_str(),
                    AuditOutcome::Denied,
                    reason.reason_code(),
                );
                return tool_error(reason.reason_code(), reason.message());
            }
        };

        let guard = self.activity.begin_operation_scoped(
            ctx.connection_id,
            ctx.request_id.clone(),
            ctx.pre_cancel.clone(),
            agent_id,
            Some(host_id.clone()),
            Some(session_id.clone()),
            None,
            McpAction::TerminalRead,
        );

        match self
            .sessions
            .read_terminal(&host_id, &session_id, after_seq, wait_ms, guard.cancellation())
            .await
        {
            Ok(snapshot) => {
                // Use this call's original grant and service epoch. A new
                // grant cannot revive a revoked read, and a natural exit
                // never authorizes a later lookup of the removed session.
                let cancelled = guard.cancel_reason()
                    .or_else(|| ctx.pre_cancel.as_ref().and_then(CancellationHandle::reason))
                    .or_else(|| (!lease.is_still_valid()).then_some(CancelReason::Revoked));
                if let Some(reason) = cancelled {
                    return self.audit_terminal_error(
                        ctx,
                        agent_id,
                        &host_id,
                        Some(&session_id),
                        McpAction::TerminalRead,
                        TerminalOpError::Cancelled(reason),
                    );
                }
                self.record_tool_audit(ctx, 
                    Some(agent_id),
                    Some(&host_id),
                    Some(&session_id),
                    McpAction::TerminalRead.as_str(),
                    AuditOutcome::Allowed,
                    "ok",
                );
                tool_ok(json!(snapshot))
            }
            Err(err) => self.audit_terminal_error(ctx, 
                agent_id,
                &host_id,
                Some(&session_id),
                McpAction::TerminalRead,
                err,
            ),
        }
    }

    async fn tool_terminal_write(&self, agent_id: &str, args: Value, ctx: &RequestContext) -> Value {
        let Some(host_id) = required_str(&args, "host_id") else {
            return tool_error("invalid_arguments", "Missing required host_id");
        };
        let Some(session_id) = required_str(&args, "session_id") else {
            return tool_error("invalid_arguments", "Missing required session_id");
        };
        let text = args.get("text").and_then(Value::as_str);
        let press_enter = args
            .get("press_enter")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let resize = args.get("resize").and_then(|v| {
            let cols = v.get("cols")?.as_u64()? as u16;
            let rows = v.get("rows")?.as_u64()? as u16;
            Some((cols, rows))
        });

        if text.is_none() && !press_enter && resize.is_none() {
            return tool_error(
                "invalid_arguments",
                "Provide text, press_enter, or resize",
            );
        }

        let scope = GrantScope::Session {
            session_id: session_id.clone(),
        };
        let lease = match self
            .policy
            .authorize(agent_id, &host_id, McpAction::TerminalWrite, &scope)
        {
            Ok(lease) => lease,
            Err(reason) => {
                self.record_tool_audit(
                    ctx,
                    Some(agent_id),
                    Some(&host_id),
                    Some(&session_id),
                    McpAction::TerminalWrite.as_str(),
                    AuditOutcome::Denied,
                    reason.reason_code(),
                );
                return tool_error(reason.reason_code(), reason.message());
            }
        };

        let guard = self.activity.begin_operation_scoped(
            ctx.connection_id,
            ctx.request_id.clone(),
            ctx.pre_cancel.clone(),
            agent_id,
            Some(host_id.clone()),
            Some(session_id.clone()),
            None,
            McpAction::TerminalWrite,
        );
        let mut cancel = guard.cancellation();
        let allow = Self::make_outbound_guard(lease.clone(), cancel.clone());

        if !lease.is_still_valid() {
            self.record_tool_audit(
                ctx,
                Some(agent_id),
                Some(&host_id),
                Some(&session_id),
                McpAction::TerminalWrite.as_str(),
                AuditOutcome::Cancelled,
                DenialReason::Revoked.reason_code(),
            );
            return tool_error(
                DenialReason::Revoked.reason_code(),
                DenialReason::Revoked.message(),
            );
        }

        // Apply and await resize confirmation BEFORE writing any text so
        // resize-before-text ordering is preserved and mirrors only update
        // after UI/driver acceptance.
        if let Some((cols, rows)) = resize
            && let Err(err) = self
                .sessions
                .resize_terminal(
                    &host_id,
                    &session_id,
                    cols,
                    rows,
                    allow.clone(),
                    &mut cancel,
                )
                .await
        {
            return self.audit_terminal_error(
                ctx,
                agent_id,
                &host_id,
                Some(&session_id),
                McpAction::TerminalWrite,
                err,
            );
        }

        let mut payload = Vec::new();
        if let Some(text) = text {
            payload.extend_from_slice(text.as_bytes());
        }
        if press_enter {
            payload.push(b'\r');
        }

        let bytes_written = if payload.is_empty() {
            0
        } else {
            match self
                .sessions
                .write_terminal(&host_id, &session_id, &payload, allow, &cancel)
            {
                Ok(n) => n,
                Err(err) => {
                    return self.audit_terminal_error(
                        ctx,
                        agent_id,
                        &host_id,
                        Some(&session_id),
                        McpAction::TerminalWrite,
                        err,
                    );
                }
            }
        };

        self.record_tool_audit(
            ctx,
            Some(agent_id),
            Some(&host_id),
            Some(&session_id),
            McpAction::TerminalWrite.as_str(),
            AuditOutcome::Allowed,
            "ok",
        );
        tool_ok(json!({
            "sessionId": session_id,
            "bytesWritten": bytes_written
        }))
    }

    async fn tool_terminal_close(&self, agent_id: &str, args: Value, ctx: &RequestContext) -> Value {
        let Some(host_id) = required_str(&args, "host_id") else {
            return tool_error("invalid_arguments", "Missing required host_id");
        };
        let Some(session_id) = required_str(&args, "session_id") else {
            return tool_error("invalid_arguments", "Missing required session_id");
        };

        let scope = GrantScope::Session {
            session_id: session_id.clone(),
        };
        let lease = match self
            .policy
            .authorize(agent_id, &host_id, McpAction::TerminalClose, &scope)
        {
            Ok(lease) => lease,
            Err(reason) => {
                self.record_tool_audit(
                    ctx,
                    Some(agent_id),
                    Some(&host_id),
                    Some(&session_id),
                    McpAction::TerminalClose.as_str(),
                    AuditOutcome::Denied,
                    reason.reason_code(),
                );
                return tool_error(reason.reason_code(), reason.message());
            }
        };

        let guard = self.activity.begin_operation_scoped(
            ctx.connection_id,
            ctx.request_id.clone(),
            ctx.pre_cancel.clone(),
            agent_id,
            Some(host_id.clone()),
            Some(session_id.clone()),
            None,
            McpAction::TerminalClose,
        );
        let mut cancel = guard.cancellation();
        let allow = Self::make_outbound_guard(lease, cancel.clone());

        // Wait for the UI/driver to confirm actual tab and shell closure
        // BEFORE revoking session grants or returning `closed: true`.
        match self
            .sessions
            .close_terminal(&host_id, &session_id, allow, &mut cancel)
            .await
        {
            Ok(()) => {
                self.activity.cancel_matching(CancelReason::SessionClosed, |op| {
                    op.host_id.as_deref() == Some(host_id.as_str())
                        && op.session_id.as_deref() == Some(session_id.as_str())
                        && op.action != McpAction::TerminalClose
                });
                let _ = self.policy.revoke_session(&host_id, &session_id);
                self.record_tool_audit(
                    ctx,
                    Some(agent_id),
                    Some(&host_id),
                    Some(&session_id),
                    McpAction::TerminalClose.as_str(),
                    AuditOutcome::Allowed,
                    "ok",
                );
                tool_ok(json!({ "closed": true, "sessionId": session_id }))
            }
            Err(err) => self.audit_terminal_error(
                ctx,
                agent_id,
                &host_id,
                Some(&session_id),
                McpAction::TerminalClose,
                err,
            ),
        }
    }

    // -------------------------------------------------------------------------
    // P4 Remote Single-Application Tools (strictly separated from terminal and
    // full desktop; fail-closed until P3 single-app client integration lands).
    // -------------------------------------------------------------------------

    async fn tool_list_apps(&self, agent_id: &str, args: Value, ctx: &RequestContext) -> Value {
        let Some(host_id) = required_str(&args, "host_id") else {
            return tool_error("invalid_arguments", "Missing required host_id");
        };
        if let Err(reason) =
            self.policy
                .authorize(agent_id, &host_id, McpAction::AppList, &GrantScope::Host)
        {
            self.record_tool_audit(ctx, 
                Some(agent_id),
                Some(&host_id),
                None,
                McpAction::AppList.as_str(),
                AuditOutcome::Denied,
                reason.reason_code(),
            );
            return tool_error(reason.reason_code(), reason.message());
        }
        if !self.sessions.is_host_paired(&host_id) {
            self.record_tool_audit(ctx, 
                Some(agent_id),
                Some(&host_id),
                None,
                McpAction::AppList.as_str(),
                AuditOutcome::Denied,
                DenialReason::HostNotPaired.reason_code(),
            );
            return tool_error(
                DenialReason::HostNotPaired.reason_code(),
                DenialReason::HostNotPaired.message(),
            );
        }

        let guard = self.activity.begin_operation_scoped(
            ctx.connection_id,
            ctx.request_id.clone(),
            ctx.pre_cancel.clone(),
            agent_id,
            Some(host_id.clone()),
            None,
            None,
            McpAction::AppList,
        );
        let mut cancel = guard.cancellation();
        tokio::select! {
            biased;
            reason = cancel.cancelled() => {
                self.audit_cancel(ctx, agent_id, Some(&host_id), None, McpAction::AppList, reason)
            }
            res = self.remote_apps.list_remote_apps(&host_id) => match res {
                Ok(catalog) => {
                    self.record_tool_audit(ctx, 
                        Some(agent_id),
                        Some(&host_id),
                        None,
                        McpAction::AppList.as_str(),
                        AuditOutcome::Allowed,
                        "ok",
                    );
                    tool_ok(json!(catalog))
                }
                Err(err) => self.audit_remote_app_error(ctx, agent_id, &host_id, None, McpAction::AppList, err),
            }
        }
    }

    async fn tool_launch_app(&self, agent_id: &str, args: Value, ctx: &RequestContext) -> Value {
        let Some(host_id) = required_str(&args, "host_id") else {
            return tool_error("invalid_arguments", "Missing required host_id");
        };
        let Some(app_id) = required_str(&args, "app_id") else {
            return tool_error("invalid_arguments", "Missing required app_id");
        };
        let scope = GrantScope::App {
            app_id: app_id.clone(),
        };
        if let Err(reason) =
            self.policy
                .authorize(agent_id, &host_id, McpAction::AppLaunch, &scope)
        {
            self.record_tool_audit(ctx, 
                Some(agent_id),
                Some(&host_id),
                None,
                McpAction::AppLaunch.as_str(),
                AuditOutcome::Denied,
                reason.reason_code(),
            );
            return tool_error(reason.reason_code(), reason.message());
        }
        if !self.sessions.is_host_paired(&host_id) {
            return tool_error(
                DenialReason::HostNotPaired.reason_code(),
                DenialReason::HostNotPaired.message(),
            );
        }

        let guard = self.activity.begin_operation_scoped(
            ctx.connection_id,
            ctx.request_id.clone(),
            ctx.pre_cancel.clone(),
            agent_id,
            Some(host_id.clone()),
            None,
            None,
            McpAction::AppLaunch,
        );
        let mut cancel = guard.cancellation();
        tokio::select! {
            biased;
            reason = cancel.cancelled() => {
                self.audit_cancel(ctx, agent_id, Some(&host_id), None, McpAction::AppLaunch, reason)
            }
            res = self.remote_apps.launch_remote_app(&host_id, &app_id) => match res {
                Ok(session) => {
                    self.record_tool_audit(ctx, 
                        Some(agent_id),
                        Some(&host_id),
                        Some(&session.session_id),
                        McpAction::AppLaunch.as_str(),
                        AuditOutcome::Allowed,
                        "ok",
                    );
                    tool_ok(json!({ "session": session }))
                }
                Err(err) => self.audit_remote_app_error(ctx, agent_id, &host_id, None, McpAction::AppLaunch, err),
            }
        }
    }

    async fn tool_attach_window(&self, agent_id: &str, args: Value, ctx: &RequestContext) -> Value {
        let Some(host_id) = required_str(&args, "host_id") else {
            return tool_error("invalid_arguments", "Missing required host_id");
        };
        let Some(window_id) = required_str(&args, "window_id") else {
            return tool_error("invalid_arguments", "Missing required window_id");
        };
        let scope = GrantScope::Window {
            window_id: window_id.clone(),
        };
        if let Err(reason) =
            self.policy
                .authorize(agent_id, &host_id, McpAction::AppAttachWindow, &scope)
        {
            self.record_tool_audit(ctx, 
                Some(agent_id),
                Some(&host_id),
                None,
                McpAction::AppAttachWindow.as_str(),
                AuditOutcome::Denied,
                reason.reason_code(),
            );
            return tool_error(reason.reason_code(), reason.message());
        }
        if !self.sessions.is_host_paired(&host_id) {
            return tool_error(
                DenialReason::HostNotPaired.reason_code(),
                DenialReason::HostNotPaired.message(),
            );
        }

        let guard = self.activity.begin_operation_scoped(
            ctx.connection_id,
            ctx.request_id.clone(),
            ctx.pre_cancel.clone(),
            agent_id,
            Some(host_id.clone()),
            None,
            Some(window_id.clone()),
            McpAction::AppAttachWindow,
        );
        let mut cancel = guard.cancellation();
        tokio::select! {
            biased;
            reason = cancel.cancelled() => {
                self.audit_cancel(ctx, agent_id, Some(&host_id), None, McpAction::AppAttachWindow, reason)
            }
            res = self.remote_apps.attach_remote_window(&host_id, &window_id) => match res {
                Ok(session) => {
                    self.record_tool_audit(ctx, 
                        Some(agent_id),
                        Some(&host_id),
                        Some(&session.session_id),
                        McpAction::AppAttachWindow.as_str(),
                        AuditOutcome::Allowed,
                        "ok",
                    );
                    tool_ok(json!({ "session": session }))
                }
                Err(err) => self.audit_remote_app_error(ctx, agent_id, &host_id, None, McpAction::AppAttachWindow, err),
            }
        }
    }

    async fn tool_capture_window(&self, agent_id: &str, args: Value, ctx: &RequestContext) -> Value {
        let Some(host_id) = required_str(&args, "host_id") else {
            return tool_error("invalid_arguments", "Missing required host_id");
        };
        let Some(session_id) = required_str(&args, "session_id") else {
            return tool_error("invalid_arguments", "Missing required session_id");
        };
        let Some(window_id) = required_str(&args, "window_id") else {
            return tool_error("invalid_arguments", "Missing required window_id");
        };

        let scope = GrantScope::WindowSession {
            session_id: session_id.clone(),
            window_id: window_id.clone(),
        };
        if let Err(reason) =
            self.policy
                .authorize(agent_id, &host_id, McpAction::WindowCapture, &scope)
        {
            self.record_tool_audit(ctx, 
                Some(agent_id),
                Some(&host_id),
                Some(&session_id),
                McpAction::WindowCapture.as_str(),
                AuditOutcome::Denied,
                reason.reason_code(),
            );
            return tool_error(reason.reason_code(), reason.message());
        }

        let guard = self.activity.begin_operation_scoped(
            ctx.connection_id,
            ctx.request_id.clone(),
            ctx.pre_cancel.clone(),
            agent_id,
            Some(host_id.clone()),
            Some(session_id.clone()),
            Some(window_id.clone()),
            McpAction::WindowCapture,
        );
        let mut cancel = guard.cancellation();
        tokio::select! {
            biased;
            reason = cancel.cancelled() => {
                self.audit_cancel(ctx, agent_id, Some(&host_id), Some(&session_id), McpAction::WindowCapture, reason)
            }
            res = self.remote_apps.capture_window_frame(&session_id, &window_id) => match res {
                Ok(frame) => {
                    // Re-check before returning screenshot bytes.
                    if let Err(reason) = self.policy.authorize(agent_id, &host_id, McpAction::WindowCapture, &scope) {
                        self.record_tool_audit(ctx, 
                            Some(agent_id),
                            Some(&host_id),
                            Some(&session_id),
                            McpAction::WindowCapture.as_str(),
                            AuditOutcome::Cancelled,
                            reason.reason_code(),
                        );
                        return tool_error(reason.reason_code(), reason.message());
                    }
                    self.record_tool_audit(ctx, 
                        Some(agent_id),
                        Some(&host_id),
                        Some(&session_id),
                        McpAction::WindowCapture.as_str(),
                        AuditOutcome::Allowed,
                        "ok",
                    );
                    tool_ok(json!(frame))
                }
                Err(err) => self.audit_remote_app_error(ctx, agent_id, &host_id, Some(&session_id), McpAction::WindowCapture, err),
            }
        }
    }

    async fn tool_mouse_click(&self, agent_id: &str, args: Value, ctx: &RequestContext) -> Value {
        let Some(host_id) = required_str(&args, "host_id") else {
            return tool_error("invalid_arguments", "Missing required host_id");
        };
        let Some(session_id) = required_str(&args, "session_id") else {
            return tool_error("invalid_arguments", "Missing required session_id");
        };
        let Some(window_id) = required_str(&args, "window_id") else {
            return tool_error("invalid_arguments", "Missing required window_id");
        };
        let Some(target_generation) = args.get("target_generation").and_then(Value::as_u64) else {
            return tool_error("invalid_arguments", "Missing required target_generation");
        };
        let Some(x) = args.get("x").and_then(Value::as_i64).map(|v| v as i32) else {
            return tool_error("invalid_arguments", "Missing required x coordinate");
        };
        let Some(y) = args.get("y").and_then(Value::as_i64).map(|v| v as i32) else {
            return tool_error("invalid_arguments", "Missing required y coordinate");
        };
        let button = match args.get("button").and_then(Value::as_str).unwrap_or("left") {
            "left" => MouseButton::Left,
            "right" => MouseButton::Right,
            "middle" => MouseButton::Middle,
            _ => return tool_error("invalid_arguments", "Invalid mouse button"),
        };
        let double_click = args
            .get("double_click")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        let scope = GrantScope::WindowSession {
            session_id: session_id.clone(),
            window_id: window_id.clone(),
        };
        if let Err(reason) =
            self.policy
                .authorize(agent_id, &host_id, McpAction::WindowInput, &scope)
        {
            self.record_tool_audit(ctx, 
                Some(agent_id),
                Some(&host_id),
                Some(&session_id),
                "mouse_click",
                AuditOutcome::Denied,
                reason.reason_code(),
            );
            return tool_error(reason.reason_code(), reason.message());
        }

        let guard = self.activity.begin_operation_scoped(
            ctx.connection_id,
            ctx.request_id.clone(),
            ctx.pre_cancel.clone(),
            agent_id,
            Some(host_id.clone()),
            Some(session_id.clone()),
            Some(window_id.clone()),
            McpAction::WindowInput,
        );
        let mut cancel = guard.cancellation();
        let event = WindowMouseEvent {
            x,
            y,
            button,
            double_click,
        };
        tokio::select! {
            biased;
            reason = cancel.cancelled() => {
                self.remote_apps.release_window_input(&session_id, reason.reason_code()).await;
                self.record_tool_audit(ctx, 
                    Some(agent_id),
                    Some(&host_id),
                    Some(&session_id),
                    "mouse_click",
                    AuditOutcome::Cancelled,
                    reason.reason_code(),
                );
                tool_error(reason.reason_code(), reason.message())
            }
            res = self.remote_apps.send_window_mouse(&session_id, &window_id, target_generation, event) => match res {
                Ok(()) => {
                    self.record_tool_audit(ctx, 
                        Some(agent_id),
                        Some(&host_id),
                        Some(&session_id),
                        "mouse_click",
                        AuditOutcome::Allowed,
                        "ok",
                    );
                    tool_ok(json!({ "ok": true }))
                }
                Err(err) => {
                    let outcome = if err == RemoteAppError::Unavailable {
                        AuditOutcome::Unavailable
                    } else {
                        AuditOutcome::Error
                    };
                    self.record_tool_audit(ctx, 
                        Some(agent_id),
                        Some(&host_id),
                        Some(&session_id),
                        "mouse_click",
                        outcome,
                        err.reason_code(),
                    );
                    tool_error(err.reason_code(), err.message())
                }
            }
        }
    }

    async fn tool_key_press(&self, agent_id: &str, args: Value, ctx: &RequestContext) -> Value {
        let Some(host_id) = required_str(&args, "host_id") else {
            return tool_error("invalid_arguments", "Missing required host_id");
        };
        let Some(session_id) = required_str(&args, "session_id") else {
            return tool_error("invalid_arguments", "Missing required session_id");
        };
        let Some(window_id) = required_str(&args, "window_id") else {
            return tool_error("invalid_arguments", "Missing required window_id");
        };
        let Some(target_generation) = args.get("target_generation").and_then(Value::as_u64) else {
            return tool_error("invalid_arguments", "Missing required target_generation");
        };
        let Some(key) = required_str(&args, "key") else {
            return tool_error("invalid_arguments", "Missing required key");
        };
        let pressed = args.get("pressed").and_then(Value::as_bool).unwrap_or(true);
        let repeat = args.get("repeat").and_then(Value::as_bool).unwrap_or(false);

        let scope = GrantScope::WindowSession {
            session_id: session_id.clone(),
            window_id: window_id.clone(),
        };
        if let Err(reason) =
            self.policy
                .authorize(agent_id, &host_id, McpAction::WindowInput, &scope)
        {
            self.record_tool_audit(ctx, 
                Some(agent_id),
                Some(&host_id),
                Some(&session_id),
                "key_press",
                AuditOutcome::Denied,
                reason.reason_code(),
            );
            return tool_error(reason.reason_code(), reason.message());
        }

        let guard = self.activity.begin_operation_scoped(
            ctx.connection_id,
            ctx.request_id.clone(),
            ctx.pre_cancel.clone(),
            agent_id,
            Some(host_id.clone()),
            Some(session_id.clone()),
            Some(window_id.clone()),
            McpAction::WindowInput,
        );
        let mut cancel = guard.cancellation();
        let event = WindowKeyEvent {
            key,
            pressed,
            repeat,
        };
        tokio::select! {
            biased;
            reason = cancel.cancelled() => {
                self.remote_apps.release_window_input(&session_id, reason.reason_code()).await;
                self.record_tool_audit(ctx, 
                    Some(agent_id),
                    Some(&host_id),
                    Some(&session_id),
                    "key_press",
                    AuditOutcome::Cancelled,
                    reason.reason_code(),
                );
                tool_error(reason.reason_code(), reason.message())
            }
            res = self.remote_apps.send_window_key(&session_id, &window_id, target_generation, event) => match res {
                Ok(()) => {
                    self.record_tool_audit(ctx, 
                        Some(agent_id),
                        Some(&host_id),
                        Some(&session_id),
                        "key_press",
                        AuditOutcome::Allowed,
                        "ok",
                    );
                    tool_ok(json!({ "ok": true }))
                }
                Err(err) => {
                    let outcome = if err == RemoteAppError::Unavailable {
                        AuditOutcome::Unavailable
                    } else {
                        AuditOutcome::Error
                    };
                    self.record_tool_audit(ctx, 
                        Some(agent_id),
                        Some(&host_id),
                        Some(&session_id),
                        "key_press",
                        outcome,
                        err.reason_code(),
                    );
                    tool_error(err.reason_code(), err.message())
                }
            }
        }
    }

    fn audit_cancel(
        &self,
        ctx: &RequestContext,
        agent_id: &str,
        host_id: Option<&str>,
        session_id: Option<&str>,
        action: McpAction,
        reason: CancelReason,
    ) -> Value {
        self.record_tool_audit(
            ctx,
            Some(agent_id),
            host_id,
            session_id,
            action.as_str(),
            AuditOutcome::Cancelled,
            reason.reason_code(),
        );
        tool_error(reason.reason_code(), reason.message())
    }

    fn audit_terminal_error(
        &self,
        ctx: &RequestContext,
        agent_id: &str,
        host_id: &str,
        session_id: Option<&str>,
        action: McpAction,
        err: TerminalOpError,
    ) -> Value {
        let outcome = match err {
            TerminalOpError::Cancelled(_) => AuditOutcome::Cancelled,
            TerminalOpError::HostNotPaired => AuditOutcome::Denied,
            _ => AuditOutcome::Error,
        };
        self.record_tool_audit(
            ctx,
            Some(agent_id),
            Some(host_id),
            session_id,
            action.as_str(),
            outcome,
            err.reason_code(),
        );
        tool_error(err.reason_code(), err.message())
    }

    fn audit_remote_app_error(
        &self,
        ctx: &RequestContext,
        agent_id: &str,
        host_id: &str,
        session_id: Option<&str>,
        action: McpAction,
        err: RemoteAppError,
    ) -> Value {
        let outcome = if err == RemoteAppError::Unavailable {
            AuditOutcome::Unavailable
        } else {
            AuditOutcome::Error
        };
        self.record_tool_audit(
            ctx,
            Some(agent_id),
            Some(host_id),
            session_id,
            action.as_str(),
            outcome,
            err.reason_code(),
        );
        tool_error(err.reason_code(), err.message())
    }
}

fn required_str(args: &Value, key: &str) -> Option<String> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

fn static_tool_name(name: &str) -> &'static str {
    match name {
        "list_devices" => "list_devices",
        "list_sessions" => "list_sessions",
        "terminal_open" => "terminal_open",
        "terminal_read" => "terminal_read",
        "terminal_write" => "terminal_write",
        "terminal_close" => "terminal_close",
        "list_apps" => "list_apps",
        "launch_app" => "launch_app",
        "attach_window" => "attach_window",
        "capture_window" => "capture_window",
        "mouse_click" => "mouse_click",
        "key_press" => "key_press",
        _ => "unknown_tool",
    }
}

fn tool_ok(payload: Value) -> Value {
    let text = serde_json::to_string(&payload).unwrap_or_else(|_| "{}".to_string());
    json!({
        "isError": false,
        "content": [{ "type": "text", "text": text }],
        "structuredContent": payload
    })
}

fn tool_error(reason_code: &'static str, message: &'static str) -> Value {
    let payload = json!({
        "error": message,
        "reasonCode": reason_code
    });
    let text = serde_json::to_string(&payload).unwrap_or_else(|_| message.to_string());
    json!({
        "isError": true,
        "content": [{ "type": "text", "text": text }],
        "structuredContent": payload
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp::{
        McpService, remote_app::UnavailableRemoteAppProvider, sessions::DesktopSessionSnapshot,
    };
    use crate::model::{
        state::ControlState,
        store::{ClientStoreData, PairedHostRecord},
    };

    #[tokio::test]
    async fn list_responses_never_survive_pairing_replacement_and_regrant() {
        for (action, args) in [
            (McpAction::QueryDevices, json!({})),
            (McpAction::QuerySessions, json!({})),
            (McpAction::QuerySessions, json!({"host_id": "host"})),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let mut store = ClientStoreData {
                client_id: "client".into(),
                client_name: "Mac".into(),
                hosts: vec![PairedHostRecord {
                    host_id: "host".into(),
                    host_name: "Original".into(),
                    address: "127.0.0.1".into(),
                    port: 0,
                    cert_fingerprint: "fingerprint".into(),
                    auth_token: "token".into(),
                    clipboard_enabled: false,
                    selected_display_id: None,
                    client_id: None,
                    wake_interfaces: Vec::new(),
                    power_capable: None,
                }],
            };
            let sessions = Arc::new(SessionRegistry::default());
            sessions.sync_paired_hosts(&store);
            let service = McpService::with_components(
                Arc::new(McpPolicyEngine::in_memory()),
                Arc::new(AuditLogger::open(dir.path().join("audit.jsonl"))),
                sessions,
                Arc::new(UnavailableRemoteAppProvider),
                dir.path().join("unused.sock"),
            );
            service.policy.set_enabled(true).unwrap();
            service.register_agent("agent", "Agent").unwrap();
            service
                .grant("agent", "host", action, GrantScope::Host)
                .unwrap();
            service.set_desktop_session(Some(DesktopSessionSnapshot {
                pairing_generation: service
                    .sessions
                    .pairing_for(&store.hosts[0], &store.client_id)
                    .unwrap(),
                host_id: "host".into(),
                control_state: ControlState::ViewOnly,
            }));
            let list = || {
                service
                    .dispatcher
                    .call_tool(Some("agent"), action.as_str(), args.clone())
            };
            let field = if action == McpAction::QueryDevices {
                "devices"
            } else {
                "sessions"
            };
            assert_eq!(
                list().await["structuredContent"][field][0]["hostId"],
                "host"
            );

            // Replace the pairing after the result has been collected, then
            // immediately restore the same permission for the new identity.
            let changed = Arc::clone(&service);
            *service.dispatcher.before_list_return.lock() = Some(Box::new(move || {
                store.client_id = "new-client".into();
                store.hosts[0].host_name = "Replacement".into();
                changed.sync_paired_hosts(&store);
                changed
                    .grant("agent", "host", action, GrantScope::Host)
                    .unwrap();
            }));
            let stale = list().await;
            assert_eq!(stale["isError"], true, "{stale}");
            assert!(stale["structuredContent"].get(field).is_none());
            assert!(!stale.to_string().contains("Original"));
            let fresh = list().await;
            if action == McpAction::QueryDevices {
                assert_eq!(
                    fresh["structuredContent"][field][0]["desktopSessionOpen"],
                    false
                );
                assert_eq!(
                    fresh["structuredContent"][field][0]["hostName"],
                    "Replacement"
                );
            } else {
                assert_eq!(fresh["structuredContent"][field], json!([]));
            }
        }
    }
}
