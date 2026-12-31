//! Tracks live local MCP agent connections and in-flight operations so the user
//! can inspect activity in real time and cancel matching or all operations
//! immediately on revocation or one-click Stop All.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use parking_lot::Mutex;
use serde_json::Value;
use tokio::sync::watch;

use super::policy::{McpAction, now_unix_ms};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CancelReason {
    Revoked,
    EmergencyStop,
    McpDisabled,
    HostUnpaired,
    SessionClosed,
    ClientCancelled,
}

impl CancelReason {
    pub const fn reason_code(self) -> &'static str {
        match self {
            Self::Revoked => "revoked_in_flight",
            Self::EmergencyStop => "emergency_stopped",
            Self::McpDisabled => "mcp_disabled",
            Self::HostUnpaired => "host_unpaired",
            Self::SessionClosed => "session_closed",
            Self::ClientCancelled => "client_cancelled",
        }
    }

    pub const fn message(self) -> &'static str {
        match self {
            Self::Revoked => "Operation cancelled because permission was revoked",
            Self::EmergencyStop => "Operation cancelled because the user stopped all agent actions",
            Self::McpDisabled => "Operation cancelled because local MCP was disabled",
            Self::HostUnpaired => "Operation cancelled because the Host was unpaired",
            Self::SessionClosed => "Operation cancelled because the session closed",
            Self::ClientCancelled => "Operation cancelled by the local MCP client",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectedAgentInfo {
    pub connection_id: u64,
    pub agent_id: String,
    pub connected_at_unix_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveOperationInfo {
    pub op_id: u64,
    pub connection_id: Option<u64>,
    pub request_id: Option<Value>,
    pub agent_id: String,
    pub host_id: Option<String>,
    pub session_id: Option<String>,
    pub window_id: Option<String>,
    pub action: McpAction,
    pub started_at_unix_ms: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ActivitySnapshot {
    pub connected_agents: Vec<ConnectedAgentInfo>,
    pub active_operations: Vec<ActiveOperationInfo>,
}

struct LiveOperation {
    info: ActiveOperationInfo,
    cancel_tx: watch::Sender<Option<CancelReason>>,
}

struct LiveConnection {
    info: ConnectedAgentInfo,
    disconnect_tx: watch::Sender<Option<CancelReason>>,
}

#[derive(Clone)]
pub struct CancellationHandle {
    rx: watch::Receiver<Option<CancelReason>>,
}

// Preserve the cause that stopped the request. Closing the managed shell
// during revocation must not replace HostUnpaired with SessionClosed.
fn cancel_once(tx: &watch::Sender<Option<CancelReason>>, reason: CancelReason) {
    tx.send_if_modified(|current| {
        if current.is_some() {
            return false;
        }
        *current = Some(reason);
        true
    });
}

impl CancellationHandle {
    pub fn reason(&self) -> Option<CancelReason> {
        *self.rx.borrow()
    }

    pub fn is_cancelled(&self) -> bool {
        self.reason().is_some()
    }

    pub async fn cancelled(&mut self) -> CancelReason {
        loop {
            if let Some(reason) = *self.rx.borrow() {
                return reason;
            }
            if self.rx.changed().await.is_err() {
                return CancelReason::Revoked;
            }
        }
    }

    /// Waits for an explicit cancellation reason. Returns `None` if all
    /// senders drop normally without ever sending a `CancelReason`.
    pub async fn explicit_cancel(&mut self) -> Option<CancelReason> {
        loop {
            if let Some(reason) = *self.rx.borrow() {
                return Some(reason);
            }
            if self.rx.changed().await.is_err() {
                return *self.rx.borrow();
            }
        }
    }
}

pub struct OperationGuard {
    op_id: u64,
    tracker: Arc<ActivityTracker>,
    cancel: CancellationHandle,
}

impl OperationGuard {
    pub fn cancellation(&self) -> CancellationHandle {
        self.cancel.clone()
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancel.is_cancelled()
    }

    pub fn cancel_reason(&self) -> Option<CancelReason> {
        self.cancel.reason()
    }
}

impl Drop for OperationGuard {
    fn drop(&mut self) {
        self.tracker.finish_operation(self.op_id);
    }
}

pub struct ConnectionGuard {
    connection_id: u64,
    tracker: Arc<ActivityTracker>,
    disconnect: CancellationHandle,
}

impl ConnectionGuard {
    pub fn connection_id(&self) -> u64 {
        self.connection_id
    }

    pub fn disconnect_signal(&self) -> CancellationHandle {
        self.disconnect.clone()
    }
}

impl Drop for ConnectionGuard {
    fn drop(&mut self) {
        self.tracker.remove_connection(self.connection_id);
    }
}

struct LiveRequest {
    connection_id: u64,
    request_id: Value,
    cancel_tx: watch::Sender<Option<CancelReason>>,
}

/// Pre-registered request slot created in receive order on the IPC reader loop
/// BEFORE spawning the request handler, so an immediately following
/// `notifications/cancelled` can never race ahead of registration.
pub struct RequestRegistration {
    slot_id: u64,
    tracker: Arc<ActivityTracker>,
    cancel: CancellationHandle,
}

impl RequestRegistration {
    pub fn cancellation(&self) -> CancellationHandle {
        self.cancel.clone()
    }
}

impl Drop for RequestRegistration {
    fn drop(&mut self) {
        self.tracker.finish_request(self.slot_id);
    }
}

pub struct ActivityTracker {
    next_id: AtomicU64,
    connections: Mutex<HashMap<u64, LiveConnection>>,
    requests: Mutex<HashMap<u64, LiveRequest>>,
    operations: Mutex<HashMap<u64, LiveOperation>>,
}

impl Default for ActivityTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl ActivityTracker {
    pub fn new() -> Self {
        Self {
            next_id: AtomicU64::new(1),
            connections: Mutex::new(HashMap::new()),
            requests: Mutex::new(HashMap::new()),
            operations: Mutex::new(HashMap::new()),
        }
    }

    /// Allocates a unique local IPC connection ID at accept time before any
    /// request is dispatched so pre-registered request slots always have a
    /// stable connection ID.
    pub fn next_connection_id(&self) -> u64 {
        self.next_id.fetch_add(1, Ordering::SeqCst)
    }

    pub fn register_connection(
        self: &Arc<Self>,
        agent_id: impl Into<String>,
    ) -> ConnectionGuard {
        let connection_id = self.next_connection_id();
        self.register_connection_with_id(connection_id, agent_id)
    }

    pub fn register_connection_with_id(
        self: &Arc<Self>,
        connection_id: u64,
        agent_id: impl Into<String>,
    ) -> ConnectionGuard {
        let (disconnect_tx, disconnect_rx) = watch::channel(None);
        let info = ConnectedAgentInfo {
            connection_id,
            agent_id: agent_id.into(),
            connected_at_unix_ms: now_unix_ms(),
        };
        self.connections.lock().insert(
            connection_id,
            LiveConnection {
                info,
                disconnect_tx,
            },
        );
        ConnectionGuard {
            connection_id,
            tracker: Arc::clone(self),
            disconnect: CancellationHandle { rx: disconnect_rx },
        }
    }

    /// Registers an incoming request synchronously in receive order before
    /// spawning its handler so immediate `notifications/cancelled` is never lost.
    pub fn register_request(
        self: &Arc<Self>,
        connection_id: u64,
        request_id: Value,
    ) -> RequestRegistration {
        let slot_id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let (cancel_tx, cancel_rx) = watch::channel(None);
        self.requests.lock().insert(
            slot_id,
            LiveRequest {
                connection_id,
                request_id,
                cancel_tx,
            },
        );
        RequestRegistration {
            slot_id,
            tracker: Arc::clone(self),
            cancel: CancellationHandle { rx: cancel_rx },
        }
    }

    fn finish_request(&self, slot_id: u64) {
        self.requests.lock().remove(&slot_id);
    }

    pub fn begin_operation(
        self: &Arc<Self>,
        agent_id: impl Into<String>,
        host_id: Option<String>,
        session_id: Option<String>,
        window_id: Option<String>,
        action: McpAction,
    ) -> OperationGuard {
        self.begin_operation_scoped(
            None, None, None, agent_id, host_id, session_id, window_id, action,
        )
    }

    /// Begins a tracked operation, optionally inheriting a pre-registered
    /// request cancellation handle so an already-cancelled request aborts
    /// immediately.
    #[allow(clippy::too_many_arguments)]
    pub fn begin_operation_scoped(
        self: &Arc<Self>,
        connection_id: Option<u64>,
        request_id: Option<Value>,
        pre_cancel: Option<CancellationHandle>,
        agent_id: impl Into<String>,
        host_id: Option<String>,
        session_id: Option<String>,
        window_id: Option<String>,
        action: McpAction,
    ) -> OperationGuard {
        let op_id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let initial = pre_cancel.as_ref().and_then(CancellationHandle::reason);
        let (cancel_tx, cancel_rx) = watch::channel(initial);
        if let Some(mut parent) = pre_cancel
            && initial.is_none()
        {
            let tx = cancel_tx.clone();
            crate::transport::client::shared_runtime().spawn(async move {
                // Only forward explicit cancellation; normal request completion
                // drops the parent sender without setting a reason and must not
                // discard already-acknowledged queued terminal frames.
                if let Some(reason) = parent.explicit_cancel().await {
                    cancel_once(&tx, reason);
                }
            });
        }
        let info = ActiveOperationInfo {
            op_id,
            connection_id,
            request_id,
            agent_id: agent_id.into(),
            host_id,
            session_id,
            window_id,
            action,
            started_at_unix_ms: now_unix_ms(),
        };
        self.operations.lock().insert(
            op_id,
            LiveOperation { info, cancel_tx },
        );
        OperationGuard {
            op_id,
            tracker: Arc::clone(self),
            cancel: CancellationHandle { rx: cancel_rx },
        }
    }

    /// Cancels both pre-registered request slots and active operations matching
    /// `(connection_id, request_id)`.
    pub fn cancel_request(
        &self,
        connection_id: Option<u64>,
        request_id: &Value,
        reason: CancelReason,
    ) -> usize {
        let mut count = 0;
        if let Some(conn_id) = connection_id {
            let reqs = self.requests.lock();
            for req in reqs.values() {
                if req.connection_id == conn_id && &req.request_id == request_id {
                    cancel_once(&req.cancel_tx, reason);
                    count += 1;
                }
            }
        }
        count
            + self.cancel_matching(reason, |op| {
                op.connection_id == connection_id && op.request_id.as_ref() == Some(request_id)
            })
    }

    /// Cancels all pre-registered requests and active operations associated with
    /// one local IPC connection.
    pub fn cancel_connection(&self, connection_id: u64, reason: CancelReason) -> usize {
        let mut count = 0;
        {
            let reqs = self.requests.lock();
            for req in reqs.values() {
                if req.connection_id == connection_id {
                    cancel_once(&req.cancel_tx, reason);
                    count += 1;
                }
            }
        }
        count + self.cancel_matching(reason, |op| op.connection_id == Some(connection_id))
    }

    fn finish_operation(&self, op_id: u64) {
        self.operations.lock().remove(&op_id);
    }

    fn remove_connection(&self, connection_id: u64) {
        self.connections.lock().remove(&connection_id);
    }

    /// Cancels all in-flight operations matching the predicate.
    pub fn cancel_matching(
        &self,
        reason: CancelReason,
        predicate: impl Fn(&ActiveOperationInfo) -> bool,
    ) -> usize {
        let ops = self.operations.lock();
        let mut count = 0;
        for op in ops.values() {
            if predicate(&op.info) {
                cancel_once(&op.cancel_tx, reason);
                count += 1;
            }
        }
        count
    }

    /// Disconnects all active local IPC connections belonging to one agent.
    pub fn disconnect_agent(&self, agent_id: &str, reason: CancelReason) -> usize {
        let conns = self.connections.lock();
        let mut count = 0;
        for conn in conns.values() {
            if conn.info.agent_id == agent_id {
                let _ = conn.disconnect_tx.send(Some(reason));
                count += 1;
            }
        }
        count
    }

    /// Immediately cancels every in-flight operation and disconnects every
    /// local agent connection.
    pub fn cancel_all(&self, reason: CancelReason) -> (usize, usize) {
        {
            let reqs = self.requests.lock();
            for req in reqs.values() {
                cancel_once(&req.cancel_tx, reason);
            }
        }
        let ops_cancelled = {
            let ops = self.operations.lock();
            for op in ops.values() {
                cancel_once(&op.cancel_tx, reason);
            }
            ops.len()
        };
        let conns_closed = {
            let conns = self.connections.lock();
            for conn in conns.values() {
                let _ = conn.disconnect_tx.send(Some(reason));
            }
            conns.len()
        };
        (ops_cancelled, conns_closed)
    }

    pub fn snapshot(&self) -> ActivitySnapshot {
        let mut connected_agents: Vec<_> = self
            .connections
            .lock()
            .values()
            .map(|c| c.info.clone())
            .collect();
        connected_agents.sort_by_key(|c| c.connection_id);

        let mut active_operations: Vec<_> = self
            .operations
            .lock()
            .values()
            .map(|o| o.info.clone())
            .collect();
        active_operations.sort_by_key(|o| o.op_id);

        ActivitySnapshot {
            connected_agents,
            active_operations,
        }
    }
}
