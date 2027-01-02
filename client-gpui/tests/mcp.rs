//! End-to-end positive and negative tests for DeskPane's local MCP service.
//!
//! Uses isolated temporary directories and an in-process local `HostRuntime`
//! with real TLS + PTY terminals so no personal profile or session is touched.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use deskpane_gpui::mcp::McpService;
use deskpane_gpui::mcp::activity::CancelReason;
use deskpane_gpui::mcp::audit::{AuditLogger, AuditOutcome};
use deskpane_gpui::mcp::policy::{GrantScope, McpAction, McpPolicyEngine, McpPolicyStore};
use deskpane_gpui::mcp::protocol::JsonRpcRequest;
use deskpane_gpui::mcp::remote_app::{
    BoxFuture, RemoteAppCatalog, RemoteAppDescriptor, RemoteAppError, RemoteAppProvider,
    RemoteAppSessionInfo, UnavailableRemoteAppProvider, WindowCaptureFrame,
    RemoteWindowDescriptor, WindowKeyEvent, WindowMouseEvent,
};
use deskpane_gpui::mcp::sessions::{
    DesktopSessionSnapshot, SessionRegistry, TerminalMirror, TerminalOpError, TerminalOwner,
    TerminalSessionStatus, TerminalSink, TerminalSinkFuture,
};
use deskpane_gpui::model::state::ControlState;
use deskpane_gpui::model::store::{ClientStoreData, PairedHostRecord};
use deskpane_gpui::transport::{
    DeskPaneTransport, HostTransport, InputRejected, IrohTransport, OutboundGuard,
};
use deskpane_host::config::{HostStore, PairedClient};
use deskpane_host::desktop::mock::MockDesktopBackend;
use deskpane_host::server::start_tls_server;
use deskpane_host::session::HostRuntime;
use parking_lot::Mutex;
use serde_json::{Value, json};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Notify, watch};
use tokio::time::{sleep, timeout};

const WAIT: Duration = Duration::from_secs(20);

fn shell_echo_cmd(a: &str, b: &str) -> String {
    if cfg!(windows) {
        format!("'{a}'+'{b}'")
    } else {
        format!("printf '%s%s\\n' '{a}' '{b}'")
    }
}

struct HostFixture {
    runtime: Arc<HostRuntime>,
    fingerprint: String,
    dir: tempfile::TempDir,
}

impl HostFixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("iroh.json"), r#"{"relay_url":"off"}"#).unwrap();
        let store = HostStore::new(dir.path()).unwrap();
        let mut state = store.load_state().unwrap();
        let fingerprint = store
            .load_or_generate_tls("McpTestHost")
            .unwrap()
            .fingerprint_sha256;
        state.paired_clients = [("mac", true), ("denied", false)]
            .map(|(id, terminal_enabled)| PairedClient {
                kind: Default::default(),
                client_id: id.into(),
                client_name: id.into(),
                auth_token: format!("{id}-HOST_TOKEN_CANARY_55123"),
                clipboard_enabled: false,
                gamepad_enabled: false,
                gamepad_revision: 0,
                terminal_enabled,
                file_transfer_enabled: false,
                paired_at_unix: 1,
            })
            .into();
        let desktop = Arc::new(MockDesktopBackend::default());
        store.save_state(&state).unwrap();
        let runtime = Arc::new(HostRuntime::new(store, state, desktop, None));
        Self {
            runtime,
            fingerprint,
            dir,
        }
    }

    async fn listen(&self) -> deskpane_host::server::RunningHostServer {
        let tls = self
            .runtime
            .store
            .load_or_generate_tls("McpTestHost")
            .unwrap();
        start_tls_server("127.0.0.1:0", &tls, self.runtime.clone())
            .await
            .unwrap()
    }

    fn transport(&self) -> Arc<dyn HostTransport> {
        Arc::new(DeskPaneTransport(IrohTransport::new(
            self.dir.path().join("client.key"),
        )))
    }

    fn record(&self, host_id: &str, port: u16, client: &str) -> PairedHostRecord {
        PairedHostRecord {
            host_id: host_id.into(),
            host_name: format!("Host-{host_id}"),
            address: "127.0.0.1".into(),
            port,
            cert_fingerprint: self.fingerprint.clone(),
            auth_token: format!("{client}-HOST_TOKEN_CANARY_55123"),
            clipboard_enabled: false,
            selected_display_id: None,
            client_id: Some(client.into()),
            wake_interfaces: Vec::new(),
            power_capable: None,
        }
    }

    async fn until_no_shells(&self) {
        timeout(WAIT, async {
            while self.runtime.terminals.running_count() != 0 {
                sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .expect("remote shells did not exit");
    }
}

fn isolated_service(
    dir: &tempfile::TempDir,
    store_data: &ClientStoreData,
    transport: Option<Arc<dyn HostTransport>>,
    remote_apps: Arc<dyn RemoteAppProvider>,
) -> Arc<McpService> {
    isolated_service_at(dir.path(), store_data, transport, remote_apps)
}

fn isolated_service_at(
    dir: &std::path::Path,
    store_data: &ClientStoreData,
    transport: Option<Arc<dyn HostTransport>>,
    remote_apps: Arc<dyn RemoteAppProvider>,
) -> Arc<McpService> {
    let policy = Arc::new(McpPolicyEngine::open(McpPolicyStore::new(
        dir.join("mcp_policy.json"),
    )));
    let audit = Arc::new(AuditLogger::open(dir.join("mcp_audit.jsonl")));
    let sessions = Arc::new(SessionRegistry::new(
        store_data.client_id.clone(),
        store_data.client_name.clone(),
        transport,
    ));
    let _ = sessions.sync_paired_hosts(store_data);
    McpService::with_components(
        policy,
        audit,
        sessions,
        remote_apps,
        dir.join("mcp.sock"),
    )
}

fn is_tool_error(resp: &Value) -> bool {
    resp.get("isError").and_then(Value::as_bool).unwrap_or(false)
}

fn enable_mcp(mcp: &McpService) {
    #[cfg(unix)]
    mcp.set_enabled(true).unwrap();
    #[cfg(not(unix))]
    mcp.policy.set_enabled(true).unwrap();
}

fn host_running_elevated_windows() -> bool {
    #[cfg(windows)]
    {
        deskpane_host::elevation::is_process_elevated().unwrap_or(false)
    }
    #[cfg(not(windows))]
    {
        false
    }
}

fn reason_code(resp: &Value) -> &str {
    resp.get("structuredContent")
        .and_then(|v| v.get("reasonCode"))
        .and_then(Value::as_str)
        .unwrap_or("")
}

async fn start_cut_proxy(host_port: u16) -> (u16, watch::Sender<u32>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (cut, cut_rx) = watch::channel(0u32);
    tokio::spawn(async move {
        while let Ok((mut client, _)) = listener.accept().await {
            let mut cut = cut_rx.clone();
            cut.mark_unchanged();
            tokio::spawn(async move {
                let Ok(mut host) = TcpStream::connect(("127.0.0.1", host_port)).await else {
                    return;
                };
                tokio::select! {
                    _ = cut.changed() => {}
                    _ = tokio::io::copy_bidirectional(&mut client, &mut host) => {}
                }
            });
        }
    });
    (port, cut)
}

struct RecordingUserTabSink {
    closed: AtomicBool,
    writes: Mutex<Vec<Vec<u8>>>,
}

impl Default for RecordingUserTabSink {
    fn default() -> Self {
        Self {
            closed: AtomicBool::new(false),
            writes: Mutex::new(Vec::new()),
        }
    }
}

impl TerminalSink for RecordingUserTabSink {
    fn send_input(&self, bytes: &[u8]) -> Result<(), InputRejected> {
        self.writes.lock().push(bytes.to_vec());
        Ok(())
    }

    fn resize(&self, _cols: u16, _rows: u16) {}

    fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
    }
}

#[tokio::test]
async fn default_off_and_unknown_agents_are_refused() {
    let dir = tempfile::tempdir().unwrap();
    let store = ClientStoreData {
        client_id: "mac".into(),
        client_name: "Mac".into(),
        hosts: vec![PairedHostRecord {
            host_id: "host-a".into(),
            host_name: "BuildMac".into(),
            address: "127.0.0.1".into(),
            port: 39450,
            cert_fingerprint: "aa:bb:cc".into(),
            auth_token: "super-secret-token".into(),
            clipboard_enabled: false,
            selected_display_id: None,
            client_id: None,
            wake_interfaces: Vec::new(),
            power_capable: None,
        }],
    };
    let mcp = isolated_service(&dir, &store, None, Arc::new(UnavailableRemoteAppProvider));

    // Off by default: no socket created, initialize and tools are denied.
    assert!(!mcp.policy.is_enabled());
    assert!(!mcp.is_listening());
    assert!(!mcp.socket_path().exists());

    let init = mcp
        .dispatcher
        .handle_request(
            Some("agent-1"),
            JsonRpcRequest {
                jsonrpc: Some("2.0".into()),
                id: Some(json!(1)),
                method: "initialize".into(),
                params: json!({}),
            },
        )
        .await
        .unwrap();
    assert!(init.error.is_some());

    let denied = mcp
        .dispatcher
        .call_tool(Some("agent-1"), "list_devices", json!({}))
        .await;
    assert!(is_tool_error(&denied));
    assert_eq!(reason_code(&denied), "mcp_disabled");

    // Enable MCP: unregistered agent is still denied.
    enable_mcp(&mcp);
    let unknown = mcp
        .dispatcher
        .call_tool(Some("unknown-agent"), "list_devices", json!({}))
        .await;
    assert!(is_tool_error(&unknown));
    assert_eq!(reason_code(&unknown), "unknown_agent");

    // Register agent without grants: still denied by default.
    mcp.register_agent("agent-1", "Agent 1").unwrap();
    for (tool, args) in [
        ("list_devices", json!({})),
        ("list_sessions", json!({})),
        ("terminal_open", json!({ "host_id": "host-a" })),
        (
            "terminal_read",
            json!({ "host_id": "host-a", "session_id": "tab:host-a:1" }),
        ),
        (
            "terminal_write",
            json!({ "host_id": "host-a", "session_id": "tab:host-a:1", "text": "echo hi" }),
        ),
        (
            "terminal_close",
            json!({ "host_id": "host-a", "session_id": "tab:host-a:1" }),
        ),
    ] {
        let resp = mcp.dispatcher.call_tool(Some("agent-1"), tool, args).await;
        assert!(is_tool_error(&resp), "{tool} should be denied by default");
        assert_eq!(reason_code(&resp), "permission_denied");
    }

    mcp.shutdown();
}

#[tokio::test]
async fn p2_queries_redact_credentials_and_enforce_host_and_agent_isolation() {
    let dir = tempfile::tempdir().unwrap();
    let store = ClientStoreData {
        client_id: "mac".into(),
        client_name: "Mac".into(),
        hosts: vec![
            PairedHostRecord {
                host_id: "host-a".into(),
                host_name: "Build-A".into(),
                address: "10.0.0.55".into(),
                port: 39450,
                cert_fingerprint: "FINGERPRINT_SECRET_A".into(),
                auth_token: "AUTH_TOKEN_SECRET_A".into(),
                clipboard_enabled: false,
                selected_display_id: None,
                client_id: None,
                wake_interfaces: Vec::new(),
                power_capable: None,
            },
            PairedHostRecord {
                host_id: "host-b".into(),
                host_name: "Build-B".into(),
                address: "10.0.0.99".into(),
                port: 39450,
                cert_fingerprint: "FINGERPRINT_SECRET_B".into(),
                auth_token: "AUTH_TOKEN_SECRET_B".into(),
                clipboard_enabled: false,
                selected_display_id: None,
                client_id: None,
                wake_interfaces: Vec::new(),
                power_capable: None,
            },
        ],
    };
    let mcp = isolated_service(&dir, &store, None, Arc::new(UnavailableRemoteAppProvider));
    enable_mcp(&mcp);
    mcp.register_agent("agent-1", "Agent 1").unwrap();
    mcp.register_agent("agent-2", "Agent 2").unwrap();

    // Grant query permissions ONLY to agent-1 on host-a.
    mcp.grant("agent-1", "host-a", McpAction::QueryDevices, GrantScope::Host)
        .unwrap();
    mcp.grant("agent-1", "host-a", McpAction::QuerySessions, GrantScope::Host)
        .unwrap();

    let devices = mcp
        .dispatcher
        .call_tool(Some("agent-1"), "list_devices", json!({}))
        .await;
    assert!(!is_tool_error(&devices));
    let serialized = serde_json::to_string(&devices).unwrap();
    assert!(serialized.contains("host-a"));
    assert!(!serialized.contains("host-b"));
    // Never leak credentials, fingerprints, or raw addresses.
    assert!(!serialized.contains("AUTH_TOKEN_SECRET_A"));
    assert!(!serialized.contains("FINGERPRINT_SECRET_A"));
    assert!(!serialized.contains("10.0.0.55"));

    // Querying sessions for host-b is refused for agent-1.
    let denied_b = mcp
        .dispatcher
        .call_tool(Some("agent-1"), "list_sessions", json!({ "host_id": "host-b" }))
        .await;
    assert!(is_tool_error(&denied_b));
    assert_eq!(reason_code(&denied_b), "permission_denied");

    // agent-2 cannot reuse agent-1's grants.
    let denied_a2 = mcp
        .dispatcher
        .call_tool(Some("agent-2"), "list_devices", json!({}))
        .await;
    assert!(is_tool_error(&denied_a2));
    assert_eq!(reason_code(&denied_a2), "permission_denied");

    // Query permission never implies terminal_write.
    let write_denied = mcp
        .dispatcher
        .call_tool(
            Some("agent-1"),
            "terminal_write",
            json!({ "host_id": "host-a", "session_id": "tab:host-a:1", "text": "ls" }),
        )
        .await;
    assert!(is_tool_error(&write_denied));
    assert_eq!(reason_code(&write_denied), "permission_denied");

    mcp.shutdown();
}

#[tokio::test]
async fn p2_real_terminal_lifecycle_tab_isolation_revocation_and_audit_redaction() {
    let fixture = HostFixture::new();
    let host = fixture.listen().await;
    let dir = tempfile::tempdir().unwrap();
    let store = ClientStoreData {
        client_id: "mac".into(),
        client_name: "Mac".into(),
        hosts: vec![
            fixture.record("host-a", host.local_addr.port(), "mac"),
            fixture.record("host-denied", host.local_addr.port(), "denied"),
        ],
    };
    let mcp = isolated_service(
        &dir,
        &store,
        Some(fixture.transport()),
        Arc::new(UnavailableRemoteAppProvider),
    );
    enable_mcp(&mcp);
    mcp.register_agent("agent-term", "Terminal Agent").unwrap();
    mcp.grant("agent-term", "host-a", McpAction::TerminalOpen, GrantScope::Host)
        .unwrap();
    mcp.grant("agent-term", "host-denied", McpAction::TerminalOpen, GrantScope::Host)
        .unwrap();

    // Host-side permission check still blocks a client without terminal_enabled.
    let host_refused = mcp
        .dispatcher
        .call_tool(
            Some("agent-term"),
            "terminal_open",
            json!({ "host_id": "host-denied" }),
        )
        .await;
    assert!(is_tool_error(&host_refused));
    assert_eq!(reason_code(&host_refused), "host_refused");

    if host_running_elevated_windows() {
        let elevated = mcp
            .dispatcher
            .call_tool(Some("agent-term"), "terminal_open", json!({ "host_id": "host-a" }))
            .await;
        assert!(is_tool_error(&elevated));
        assert_eq!(reason_code(&elevated), "host_refused");
        mcp.shutdown();
        return;
    }

    // Open two independent terminal sessions on host-a.
    let open_1 = mcp
        .dispatcher
        .call_tool(Some("agent-term"), "terminal_open", json!({ "host_id": "host-a" }))
        .await;
    assert!(!is_tool_error(&open_1), "open_1 failed: {open_1}");
    let tab_1 = open_1["structuredContent"]["session"]["sessionId"]
        .as_str()
        .unwrap()
        .to_string();

    let open_2 = mcp
        .dispatcher
        .call_tool(Some("agent-term"), "terminal_open", json!({ "host_id": "host-a" }))
        .await;
    assert!(!is_tool_error(&open_2), "open_2 failed: {open_2}");
    let tab_2 = open_2["structuredContent"]["session"]["sessionId"]
        .as_str()
        .unwrap()
        .to_string();
    assert_ne!(tab_1, tab_2);

    // Opening a terminal never auto-grants read, write, or close.
    for tool in ["terminal_read", "terminal_write", "terminal_close"] {
        let mut args = json!({ "host_id": "host-a", "session_id": tab_1 });
        if tool == "terminal_write" {
            args["text"] = json!("echo nope");
        }
        let resp = mcp.dispatcher.call_tool(Some("agent-term"), tool, args).await;
        assert!(is_tool_error(&resp), "{tool} should be denied until explicitly granted");
        assert_eq!(reason_code(&resp), "permission_denied");
    }

    // Grant read ONLY on tab_1.
    mcp.grant(
        "agent-term",
        "host-a",
        McpAction::TerminalRead,
        GrantScope::Session {
            session_id: tab_1.clone(),
        },
    )
    .unwrap();
    let read_1 = mcp
        .dispatcher
        .call_tool(
            Some("agent-term"),
            "terminal_read",
            json!({ "host_id": "host-a", "session_id": tab_1 }),
        )
        .await;
    assert!(!is_tool_error(&read_1));
    // tab_2 is still denied.
    let read_2 = mcp
        .dispatcher
        .call_tool(
            Some("agent-term"),
            "terminal_read",
            json!({ "host_id": "host-a", "session_id": tab_2 }),
        )
        .await;
    assert!(is_tool_error(&read_2));
    assert_eq!(reason_code(&read_2), "permission_denied");

    // Grant write ONLY on tab_1 and execute a real command with canary markers.
    let write_grant = mcp
        .grant(
            "agent-term",
            "host-a",
            McpAction::TerminalWrite,
            GrantScope::Session {
                session_id: tab_1.clone(),
            },
        )
        .unwrap();

    // tab_2 write is still refused.
    let write_2 = mcp
        .dispatcher
        .call_tool(
            Some("agent-term"),
            "terminal_write",
            json!({
                "host_id": "host-a",
                "session_id": tab_2,
                "text": "echo blocked",
                "press_enter": true
            }),
        )
        .await;
    assert!(is_tool_error(&write_2));
    assert_eq!(reason_code(&write_2), "permission_denied");

    let cmd = shell_echo_cmd("SECRET_CMD_CANARY_", "99182_OUT_77412");
    let write_1 = mcp
        .dispatcher
        .call_tool(
            Some("agent-term"),
            "terminal_write",
            json!({
                "host_id": "host-a",
                "session_id": tab_1,
                "text": cmd,
                "press_enter": true
            }),
        )
        .await;
    assert!(!is_tool_error(&write_1), "write_1 failed: {write_1}");

    // Read real PTY output until the joined canary marker appears.
    let mut found = false;
    let mut after_seq = 0u64;
    let deadline = tokio::time::Instant::now() + WAIT;
    while tokio::time::Instant::now() < deadline {
        let snap = mcp
            .dispatcher
            .call_tool(
                Some("agent-term"),
                "terminal_read",
                json!({
                    "host_id": "host-a",
                    "session_id": tab_1,
                    "after_seq": after_seq,
                    "wait_ms": 500
                }),
            )
            .await;
        assert!(!is_tool_error(&snap));
        let sc = &snap["structuredContent"];
        after_seq = sc["outputSeq"].as_u64().unwrap_or(after_seq);
        let visible = sc["visibleText"].as_str().unwrap_or("");
        let recent = sc["recentOutput"].as_str().unwrap_or("");
        if visible.contains("SECRET_CMD_CANARY_99182_OUT_77412")
            || recent.contains("SECRET_CMD_CANARY_99182_OUT_77412")
        {
            found = true;
            break;
        }
    }
    assert!(found, "expected real shell output from tab_1");

    // Revoke write on tab_1: immediately refused afterwards.
    mcp.revoke_grant(&write_grant.grant_id).unwrap();
    let write_after_revoke = mcp
        .dispatcher
        .call_tool(
            Some("agent-term"),
            "terminal_write",
            json!({
                "host_id": "host-a",
                "session_id": tab_1,
                "text": "echo after-revoke",
                "press_enter": true
            }),
        )
        .await;
    assert!(is_tool_error(&write_after_revoke));
    assert_eq!(reason_code(&write_after_revoke), "permission_denied");

    // Grant close on tab_1, close tab_1, and verify tab_2 still refuses close.
    mcp.grant(
        "agent-term",
        "host-a",
        McpAction::TerminalClose,
        GrantScope::Session {
            session_id: tab_1.clone(),
        },
    )
    .unwrap();
    let close_1 = mcp
        .dispatcher
        .call_tool(
            Some("agent-term"),
            "terminal_close",
            json!({ "host_id": "host-a", "session_id": tab_1 }),
        )
        .await;
    assert!(!is_tool_error(&close_1));

    let close_2_denied = mcp
        .dispatcher
        .call_tool(
            Some("agent-term"),
            "terminal_close",
            json!({ "host_id": "host-a", "session_id": tab_2 }),
        )
        .await;
    assert!(is_tool_error(&close_2_denied));
    assert_eq!(reason_code(&close_2_denied), "permission_denied");

    // Audit log must never contain terminal input, terminal output, raw IDs, or credentials.
    let audit_text = std::fs::read_to_string(dir.path().join("mcp_audit.jsonl")).unwrap();
    assert!(!audit_text.is_empty());
    for forbidden in [
        "SECRET_CMD_CANARY_",
        "99182_OUT_77412",
        "HOST_TOKEN_CANARY_55123",
        "agent-term",
        "host-a",
        tab_1.as_str(),
    ] {
        assert!(
            !audit_text.contains(forbidden),
            "audit log leaked forbidden string: {forbidden}"
        );
    }

    mcp.shutdown();
    fixture.until_no_shells().await;
}

#[tokio::test]
async fn revocation_cancels_in_flight_read_and_blocks_disconnect_reconnect() {
    let fixture = HostFixture::new();
    let host = fixture.listen().await;
    let (proxy_port, cut_tx) = start_cut_proxy(host.local_addr.port()).await;
    let dir = tempfile::tempdir().unwrap();
    let store = ClientStoreData {
        client_id: "mac".into(),
        client_name: "Mac".into(),
        hosts: vec![fixture.record("host-proxy", proxy_port, "mac")],
    };
    let mcp = isolated_service(
        &dir,
        &store,
        Some(fixture.transport()),
        Arc::new(UnavailableRemoteAppProvider),
    );
    enable_mcp(&mcp);
    mcp.register_agent("agent-live", "Live Agent").unwrap();
    let open_grant = mcp
        .grant("agent-live", "host-proxy", McpAction::TerminalOpen, GrantScope::Host)
        .unwrap();

    if host_running_elevated_windows() {
        mcp.shutdown();
        return;
    }

    let opened = mcp
        .dispatcher
        .call_tool(
            Some("agent-live"),
            "terminal_open",
            json!({ "host_id": "host-proxy" }),
        )
        .await;
    assert!(!is_tool_error(&opened));
    let sid = opened["structuredContent"]["session"]["sessionId"]
        .as_str()
        .unwrap()
        .to_string();

    let read_grant = mcp
        .grant(
            "agent-live",
            "host-proxy",
            McpAction::TerminalRead,
            GrantScope::Session {
                session_id: sid.clone(),
            },
        )
        .unwrap();
    let write_grant = mcp
        .grant(
            "agent-live",
            "host-proxy",
            McpAction::TerminalWrite,
            GrantScope::Session {
                session_id: sid.clone(),
            },
        )
        .unwrap();

    // 1. In-flight revocation: start a long wait_ms=8000 read, revoke mid-flight.
    let mcp_bg = Arc::clone(&mcp);
    let sid_bg = sid.clone();
    let read_task = tokio::spawn(async move {
        mcp_bg
            .dispatcher
            .call_tool(
                Some("agent-live"),
                "terminal_read",
                json!({
                    "host_id": "host-proxy",
                    "session_id": sid_bg,
                    "after_seq": 999_999,
                    "wait_ms": 8000
                }),
            )
            .await
    });

    // Wait until the operation appears in the live activity tracker.
    timeout(Duration::from_secs(5), async {
        while mcp.activity.snapshot().active_operations.is_empty() {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("in-flight operation should appear in activity tracker");

    let start = tokio::time::Instant::now();
    mcp.revoke_grant(&read_grant.grant_id).unwrap();
    let cancelled = timeout(Duration::from_secs(2), read_task)
        .await
        .expect("in-flight read should cancel immediately on revocation")
        .unwrap();
    assert!(start.elapsed() < Duration::from_secs(2));
    assert!(is_tool_error(&cancelled));
    assert_eq!(reason_code(&cancelled), "revoked_in_flight");

    // 2. Disconnect + revocation across reconnect:
    // Cut the proxy connection; write must fail while disconnected, and after
    // revoking grants during disconnect, reconnect must not restore access.
    cut_tx.send(1).unwrap();
    timeout(Duration::from_secs(5), async {
        loop {
            let list = mcp.sessions.list_all_terminal_sessions_for_ui();
            if list
                .iter()
                .find(|s| s.session_id == sid)
                .is_some_and(|s| s.status != "online")
            {
                break;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("terminal should observe disconnect");

    // Write while disconnected is refused and never queued.
    let offline_write = mcp
        .dispatcher
        .call_tool(
            Some("agent-live"),
            "terminal_write",
            json!({
                "host_id": "host-proxy",
                "session_id": sid,
                "text": "echo offline",
                "press_enter": true
            }),
        )
        .await;
    assert!(is_tool_error(&offline_write));
    assert_eq!(reason_code(&offline_write), "terminal_not_connected");

    // Revoke remaining grants while disconnected: session refuses to resume and
    // any subsequent call fails even if connectivity returns.
    mcp.revoke_grant(&write_grant.grant_id).unwrap();
    mcp.revoke_grant(&open_grant.grant_id).unwrap();
    let after_reconnect_write = mcp
        .dispatcher
        .call_tool(
            Some("agent-live"),
            "terminal_write",
            json!({
                "host_id": "host-proxy",
                "session_id": sid,
                "text": "echo denied",
                "press_enter": true
            }),
        )
        .await;
    assert!(is_tool_error(&after_reconnect_write));
    assert_eq!(reason_code(&after_reconnect_write), "permission_denied");

    mcp.shutdown();
}

#[tokio::test]
async fn stop_all_cancels_in_flight_blocks_new_calls_and_preserves_user_tabs() {
    let fixture = HostFixture::new();
    let host = fixture.listen().await;
    let dir = tempfile::tempdir().unwrap();
    let store = ClientStoreData {
        client_id: "mac".into(),
        client_name: "Mac".into(),
        hosts: vec![fixture.record("host-stop", host.local_addr.port(), "mac")],
    };
    let mcp = isolated_service(
        &dir,
        &store,
        Some(fixture.transport()),
        Arc::new(UnavailableRemoteAppProvider),
    );
    enable_mcp(&mcp);
    mcp.register_agent("agent-stop", "Stop Agent").unwrap();
    mcp.grant("agent-stop", "host-stop", McpAction::TerminalOpen, GrantScope::Host)
        .unwrap();

    // Register a simulated user-owned interactive terminal tab.
    let user_sink = Arc::new(RecordingUserTabSink::default());
    let user_mirror = Arc::new(TerminalMirror::new(
        "tab:host-stop:1".into(),
        "host-stop".into(),
        TerminalOwner::UserTab,
        100,
        30,
    ));
    user_mirror.set_status(TerminalSessionStatus::Online, 1, Some("r1".into()), None, None);
    mcp.sessions.register_user_terminal_with_mirror(
        mcp.sessions.pairing_for(&store.hosts[0], &store.client_id).unwrap(),
        Arc::clone(&user_mirror),
        user_sink.clone(),
    );

    mcp.grant(
        "agent-stop",
        "host-stop",
        McpAction::TerminalRead,
        GrantScope::Session {
            session_id: "tab:host-stop:1".into(),
        },
    )
    .unwrap();

    // Also open an MCP-owned terminal session when the Host is not running elevated.
    if !host_running_elevated_windows() {
        let opened = mcp
            .dispatcher
            .call_tool(
                Some("agent-stop"),
                "terminal_open",
                json!({ "host_id": "host-stop" }),
            )
            .await;
        assert!(!is_tool_error(&opened));
    }

    // Start an in-flight read against the user tab.
    let mcp_bg = Arc::clone(&mcp);
    let read_task = tokio::spawn(async move {
        mcp_bg
            .dispatcher
            .call_tool(
                Some("agent-stop"),
                "terminal_read",
                json!({
                    "host_id": "host-stop",
                    "session_id": "tab:host-stop:1",
                    "after_seq": 500,
                    "wait_ms": 8000
                }),
            )
            .await
    });

    timeout(Duration::from_secs(5), async {
        while mcp.activity.snapshot().active_operations.is_empty() {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();

    // One-click Stop All!
    mcp.emergency_stop_all_async().await.unwrap();

    // 1. In-flight read cancels immediately.
    let res = timeout(Duration::from_secs(2), read_task)
        .await
        .expect("Stop All must cancel in-flight read immediately")
        .unwrap();
    assert!(is_tool_error(&res));
    assert_eq!(reason_code(&res), "emergency_stopped");

    // 2. Subsequent calls are refused.
    let next_call = mcp
        .dispatcher
        .call_tool(
            Some("agent-stop"),
            "terminal_read",
            json!({ "host_id": "host-stop", "session_id": "tab:host-stop:1" }),
        )
        .await;
    assert!(is_tool_error(&next_call));
    assert_eq!(reason_code(&next_call), "emergency_stopped");

    // 3. Socket is shut down and unlinked.
    assert!(!mcp.is_listening());
    assert!(!mcp.socket_path().exists());

    // 4. MCP-owned shell exited on the Host.
    fixture.until_no_shells().await;

    // 5. User's own interactive terminal tab was NEVER closed!
    assert!(!user_sink.closed.load(Ordering::SeqCst));
}

#[tokio::test]
async fn host_unpair_and_repair_invalidate_grants_immediately() {
    let dir = tempfile::tempdir().unwrap();
    let initial = ClientStoreData {
        client_id: "mac".into(),
        client_name: "Mac".into(),
        hosts: vec![PairedHostRecord {
            host_id: "host-x".into(),
            host_name: "Host X".into(),
            address: "127.0.0.1".into(),
            port: 39450,
            cert_fingerprint: "fp-1".into(),
            auth_token: "tok-1".into(),
            clipboard_enabled: false,
            selected_display_id: None,
            client_id: None,
            wake_interfaces: Vec::new(),
            power_capable: None,
        }],
    };
    let mcp = isolated_service(&dir, &initial, None, Arc::new(UnavailableRemoteAppProvider));
    enable_mcp(&mcp);
    mcp.register_agent("agent-x", "Agent X").unwrap();
    mcp.grant("agent-x", "host-x", McpAction::QueryDevices, GrantScope::Host)
        .unwrap();

    let ok = mcp
        .dispatcher
        .call_tool(Some("agent-x"), "list_devices", json!({}))
        .await;
    assert!(!is_tool_error(&ok));

    // Re-pairing with a rotated auth_token must invalidate old grants.
    let repaired = ClientStoreData {
        client_id: "mac".into(),
        client_name: "Mac".into(),
        hosts: vec![PairedHostRecord {
            host_id: "host-x".into(),
            host_name: "Host X".into(),
            address: "127.0.0.1".into(),
            port: 39450,
            cert_fingerprint: "fp-1".into(),
            auth_token: "tok-2-rotated".into(),
            clipboard_enabled: false,
            selected_display_id: None,
            client_id: None,
            wake_interfaces: Vec::new(),
            power_capable: None,
        }],
    };
    mcp.sync_paired_hosts(&repaired);
    let denied = mcp
        .dispatcher
        .call_tool(Some("agent-x"), "list_devices", json!({}))
        .await;
    assert!(is_tool_error(&denied));
    assert_eq!(reason_code(&denied), "permission_denied");

    mcp.shutdown();
}

#[cfg(unix)]
#[tokio::test]
async fn local_unix_socket_enforces_owner_permissions_and_drops_on_stop_all() {
    use std::os::unix::fs::PermissionsExt;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::UnixStream;

    let dir = tempfile::tempdir().unwrap();
    let store = ClientStoreData {
        client_id: "mac".into(),
        client_name: "Mac".into(),
        hosts: vec![PairedHostRecord {
            host_id: "host-sock".into(),
            host_name: "SockHost".into(),
            address: "127.0.0.1".into(),
            port: 39450,
            cert_fingerprint: "fp-sock".into(),
            auth_token: "tok-sock".into(),
            clipboard_enabled: false,
            selected_display_id: None,
            client_id: None,
            wake_interfaces: Vec::new(),
            power_capable: None,
        }],
    };
    let mcp = isolated_service(&dir, &store, None, Arc::new(UnavailableRemoteAppProvider));
    mcp.set_enabled(true).unwrap();
    mcp.register_agent("sock-agent", "Sock Agent").unwrap();
    mcp.grant("sock-agent", "host-sock", McpAction::QueryDevices, GrantScope::Host)
        .unwrap();

    // Socket permissions must be owner-only (0600).
    let mode = std::fs::metadata(mcp.socket_path()).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);

    let stream = UnixStream::connect(mcp.socket_path()).await.unwrap();
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);

    write_half
        .write_all(b"{\"deskpaneMcpAgent\":\"sock-agent\"}\n")
        .await
        .unwrap();
    write_half
        .write_all(
            b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{}}\n",
        )
        .await
        .unwrap();
    write_half
        .write_all(
            b"{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/call\",\"params\":{\"name\":\"list_devices\",\"arguments\":{}}}\n",
        )
        .await
        .unwrap();
    write_half.flush().await.unwrap();

    let mut line1 = String::new();
    let mut line2 = String::new();
    timeout(Duration::from_secs(5), reader.read_line(&mut line1))
        .await
        .unwrap()
        .unwrap();
    timeout(Duration::from_secs(5), reader.read_line(&mut line2))
        .await
        .unwrap()
        .unwrap();

    let resp1: Value = serde_json::from_str(&line1).unwrap();
    let resp2: Value = serde_json::from_str(&line2).unwrap();
    let (init_resp, list_resp) = if resp1["id"] == 1 {
        (resp1, resp2)
    } else {
        (resp2, resp1)
    };
    assert!(init_resp["result"]["protocolVersion"].is_string());
    assert_eq!(list_resp["result"]["isError"], json!(false));
    assert_eq!(
        list_resp["result"]["structuredContent"]["devices"][0]["hostId"],
        json!("host-sock")
    );

    // Live activity must show the connected agent.
    assert_eq!(mcp.activity.snapshot().connected_agents.len(), 1);

    // Stop All drops the local socket connection immediately and removes the socket.
    mcp.emergency_stop_all_async().await.unwrap();
    let mut eof_line = String::new();
    let n = timeout(Duration::from_secs(2), reader.read_line(&mut eof_line))
        .await
        .expect("socket should close immediately on Stop All")
        .unwrap();
    assert_eq!(n, 0);
    assert!(!mcp.socket_path().exists());
}

// -----------------------------------------------------------------------------
// P4 Remote Single-Application Boundary Tests
// -----------------------------------------------------------------------------

struct StubRemoteAppProvider {
    focus_generation: AtomicU64,
    clicks_delivered: AtomicUsize,
    release_all_calls: AtomicUsize,
    block_key_press: AtomicBool,
    key_gate: Notify,
}

impl StubRemoteAppProvider {
    fn new() -> Self {
        Self {
            focus_generation: AtomicU64::new(1),
            clicks_delivered: AtomicUsize::new(0),
            release_all_calls: AtomicUsize::new(0),
            block_key_press: AtomicBool::new(false),
            key_gate: Notify::new(),
        }
    }
}

impl RemoteAppProvider for StubRemoteAppProvider {
    fn is_available(&self) -> bool {
        true
    }

    fn list_remote_apps<'a>(
        &'a self,
        host_id: &'a str,
    ) -> BoxFuture<'a, Result<RemoteAppCatalog, RemoteAppError>> {
        let host_id = host_id.to_string();
        Box::pin(async move {
            Ok(RemoteAppCatalog {
                host_id,
                apps: vec![RemoteAppDescriptor {
                    app_id: "app-editor".into(),
                    name: "Editor".into(),
                }],
                windows: vec![RemoteWindowDescriptor {
                    window_id: "win-1".into(),
                    app_id: "app-editor".into(),
                    title: "Project A".into(),
                    focused: true,
                }],
            })
        })
    }

    fn launch_remote_app<'a>(
        &'a self,
        host_id: &'a str,
        app_id: &'a str,
    ) -> BoxFuture<'a, Result<RemoteAppSessionInfo, RemoteAppError>> {
        let host_id = host_id.to_string();
        let app_id = app_id.to_string();
        let generation = self.focus_generation.load(Ordering::SeqCst);
        Box::pin(async move {
            Ok(RemoteAppSessionInfo {
                session_id: "app-sess-1".into(),
                host_id,
                app_id,
                window_id: "win-1".into(),
                stream_id: 1,
                focused: true,
                target_generation: generation,
            })
        })
    }

    fn attach_remote_window<'a>(
        &'a self,
        host_id: &'a str,
        window_id: &'a str,
    ) -> BoxFuture<'a, Result<RemoteAppSessionInfo, RemoteAppError>> {
        let host_id = host_id.to_string();
        let window_id = window_id.to_string();
        let generation = self.focus_generation.load(Ordering::SeqCst);
        Box::pin(async move {
            Ok(RemoteAppSessionInfo {
                session_id: "app-sess-1".into(),
                host_id,
                app_id: "app-editor".into(),
                window_id,
                stream_id: 1,
                focused: true,
                target_generation: generation,
            })
        })
    }

    fn list_remote_app_sessions(&self) -> Vec<RemoteAppSessionInfo> {
        vec![]
    }

    fn disconnect_remote_app<'a>(
        &'a self,
        _session_id: &'a str,
    ) -> BoxFuture<'a, Result<(), RemoteAppError>> {
        Box::pin(async { Ok(()) })
    }

    fn quit_remote_app<'a>(
        &'a self,
        _session_id: &'a str,
        _confirm: bool,
    ) -> BoxFuture<'a, Result<(), RemoteAppError>> {
        Box::pin(async { Ok(()) })
    }

    fn capture_window_frame<'a>(
        &'a self,
        session_id: &'a str,
        expected_window_id: &'a str,
    ) -> BoxFuture<'a, Result<WindowCaptureFrame, RemoteAppError>> {
        let session_id = session_id.to_string();
        let window_id = expected_window_id.to_string();
        let generation = self.focus_generation.load(Ordering::SeqCst);
        Box::pin(async move {
            Ok(WindowCaptureFrame {
                session_id,
                window_id,
                width: 640,
                height: 480,
                mime_type: "image/png".into(),
                image_base64: "SCREENSHOT_PIXELS_CANARY_33219".into(),
                target_generation: generation,
                captured_at_unix_ms: 1,
            })
        })
    }

    fn send_window_mouse<'a>(
        &'a self,
        _session_id: &'a str,
        _expected_window_id: &'a str,
        expected_target_generation: u64,
        _event: WindowMouseEvent,
    ) -> BoxFuture<'a, Result<(), RemoteAppError>> {
        let current = self.focus_generation.load(Ordering::SeqCst);
        Box::pin(async move {
            if expected_target_generation != current {
                return Err(RemoteAppError::FocusChanged);
            }
            self.clicks_delivered.fetch_add(1, Ordering::SeqCst);
            Ok(())
        })
    }

    fn send_window_key<'a>(
        &'a self,
        _session_id: &'a str,
        _expected_window_id: &'a str,
        expected_target_generation: u64,
        _event: WindowKeyEvent,
    ) -> BoxFuture<'a, Result<(), RemoteAppError>> {
        let current = self.focus_generation.load(Ordering::SeqCst);
        let should_block = self.block_key_press.load(Ordering::SeqCst);
        Box::pin(async move {
            if expected_target_generation != current {
                return Err(RemoteAppError::FocusChanged);
            }
            if should_block {
                self.key_gate.notified().await;
            }
            Ok(())
        })
    }

    fn release_window_input<'a>(
        &'a self,
        _session_id: &'a str,
        _reason: &'a str,
    ) -> BoxFuture<'a, ()> {
        self.release_all_calls.fetch_add(1, Ordering::SeqCst);
        Box::pin(async {})
    }

    fn release_all_remote_app_inputs<'a>(&'a self, _reason: &'a str) -> BoxFuture<'a, ()> {
        self.release_all_calls.fetch_add(1, Ordering::SeqCst);
        Box::pin(async {})
    }
}

#[tokio::test]
async fn p4_production_provider_fails_closed_honestly_until_single_app_lands() {
    let dir = tempfile::tempdir().unwrap();
    let store = ClientStoreData {
        client_id: "mac".into(),
        client_name: "Mac".into(),
        hosts: vec![PairedHostRecord {
            host_id: "host-p4".into(),
            host_name: "WinHost".into(),
            address: "127.0.0.1".into(),
            port: 39450,
            cert_fingerprint: "fp-p4".into(),
            auth_token: "tok-p4".into(),
            clipboard_enabled: false,
            selected_display_id: None,
            client_id: None,
            wake_interfaces: Vec::new(),
            power_capable: None,
        }],
    };
    let mcp = isolated_service(&dir, &store, None, Arc::new(UnavailableRemoteAppProvider));
    enable_mcp(&mcp);
    mcp.register_agent("agent-p4", "P4 Agent").unwrap();

    // Unauthorized call is denied before reaching the provider.
    let unauth = mcp
        .dispatcher
        .call_tool(
            Some("agent-p4"),
            "capture_window",
            json!({ "host_id": "host-p4", "session_id": "s1", "window_id": "w1" }),
        )
        .await;
    assert!(is_tool_error(&unauth));
    assert_eq!(reason_code(&unauth), "permission_denied");

    // Authorized call honestly reports single_app_unavailable (never fakes success).
    mcp.grant("agent-p4", "host-p4", McpAction::AppList, GrantScope::Host)
        .unwrap();
    let unavailable = mcp
        .dispatcher
        .call_tool(Some("agent-p4"), "list_apps", json!({ "host_id": "host-p4" }))
        .await;
    assert!(is_tool_error(&unavailable));
    assert_eq!(reason_code(&unavailable), "single_app_unavailable");
    assert_eq!(
        mcp.audit.recent(1)[0].outcome,
        AuditOutcome::Unavailable
    );

    mcp.shutdown();
}

#[tokio::test]
async fn p4_window_scope_isolation_expired_focus_and_stop_all_key_release() {
    let dir = tempfile::tempdir().unwrap();
    let store = ClientStoreData {
        client_id: "mac".into(),
        client_name: "Mac".into(),
        hosts: vec![PairedHostRecord {
            host_id: "host-p4".into(),
            host_name: "WinHost".into(),
            address: "127.0.0.1".into(),
            port: 39450,
            cert_fingerprint: "fp-p4".into(),
            auth_token: "tok-p4".into(),
            clipboard_enabled: false,
            selected_display_id: None,
            client_id: None,
            wake_interfaces: Vec::new(),
            power_capable: None,
        }],
    };
    let stub = Arc::new(StubRemoteAppProvider::new());
    let mcp = isolated_service(&dir, &store, None, stub.clone());
    enable_mcp(&mcp);
    mcp.register_agent("agent-p4", "P4 Agent").unwrap();

    // Grant WindowCapture ONLY on (app-sess-1, win-1).
    mcp.grant(
        "agent-p4",
        "host-p4",
        McpAction::WindowCapture,
        GrantScope::WindowSession {
            session_id: "app-sess-1".into(),
            window_id: "win-1".into(),
        },
    )
    .unwrap();

    // 1. Capture succeeds on win-1.
    let cap_ok = mcp
        .dispatcher
        .call_tool(
            Some("agent-p4"),
            "capture_window",
            json!({ "host_id": "host-p4", "session_id": "app-sess-1", "window_id": "win-1" }),
        )
        .await;
    assert!(!is_tool_error(&cap_ok));

    // 2. Another window win-2 is refused.
    let cap_other = mcp
        .dispatcher
        .call_tool(
            Some("agent-p4"),
            "capture_window",
            json!({ "host_id": "host-p4", "session_id": "app-sess-1", "window_id": "win-2" }),
        )
        .await;
    assert!(is_tool_error(&cap_other));
    assert_eq!(reason_code(&cap_other), "permission_denied");

    // 3. Screenshot grant never implies keyboard/mouse or terminal access.
    let click_denied = mcp
        .dispatcher
        .call_tool(
            Some("agent-p4"),
            "mouse_click",
            json!({
                "host_id": "host-p4",
                "session_id": "app-sess-1",
                "window_id": "win-1",
                "target_generation": 1,
                "x": 100,
                "y": 100
            }),
        )
        .await;
    assert!(is_tool_error(&click_denied));
    assert_eq!(reason_code(&click_denied), "permission_denied");

    // 4. Grant WindowInput separately on (app-sess-1, win-1).
    mcp.grant(
        "agent-p4",
        "host-p4",
        McpAction::WindowInput,
        GrantScope::WindowSession {
            session_id: "app-sess-1".into(),
            window_id: "win-1".into(),
        },
    )
    .unwrap();

    let click_ok = mcp
        .dispatcher
        .call_tool(
            Some("agent-p4"),
            "mouse_click",
            json!({
                "host_id": "host-p4",
                "session_id": "app-sess-1",
                "window_id": "win-1",
                "target_generation": 1,
                "x": 120,
                "y": 80
            }),
        )
        .await;
    assert!(!is_tool_error(&click_ok));
    assert_eq!(stub.clicks_delivered.load(Ordering::SeqCst), 1);

    // 5. Move focus away (target_generation becomes 2): expired click with gen 1 must NOT hit.
    stub.focus_generation.store(2, Ordering::SeqCst);
    let expired_click = mcp
        .dispatcher
        .call_tool(
            Some("agent-p4"),
            "mouse_click",
            json!({
                "host_id": "host-p4",
                "session_id": "app-sess-1",
                "window_id": "win-1",
                "target_generation": 1,
                "x": 120,
                "y": 80
            }),
        )
        .await;
    assert!(is_tool_error(&expired_click));
    assert_eq!(reason_code(&expired_click), "window_focus_changed");
    assert_eq!(stub.clicks_delivered.load(Ordering::SeqCst), 1);

    // 6. Queue an in-flight key_press and trigger Stop All -> cancels immediately
    //    and releases all held remote-app inputs.
    stub.block_key_press.store(true, Ordering::SeqCst);
    let mcp_bg = Arc::clone(&mcp);
    let key_task = tokio::spawn(async move {
        mcp_bg
            .dispatcher
            .call_tool(
                Some("agent-p4"),
                "key_press",
                json!({
                    "host_id": "host-p4",
                    "session_id": "app-sess-1",
                    "window_id": "win-1",
                    "target_generation": 2,
                    "key": "Return",
                    "pressed": true
                }),
            )
            .await
    });

    timeout(Duration::from_secs(5), async {
        while mcp.activity.snapshot().active_operations.is_empty() {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();

    mcp.emergency_stop_all_async().await.unwrap();
    let cancelled_key = timeout(Duration::from_secs(2), key_task)
        .await
        .expect("in-flight key_press must cancel on Stop All")
        .unwrap();
    assert!(is_tool_error(&cancelled_key));
    assert_eq!(reason_code(&cancelled_key), "emergency_stopped");
    assert!(stub.release_all_calls.load(Ordering::SeqCst) >= 1);

    // Audit log must never contain screenshot bytes!
    let audit_text = std::fs::read_to_string(dir.path().join("mcp_audit.jsonl")).unwrap();
    assert!(!audit_text.contains("SCREENSHOT_PIXELS_CANARY_33219"));
}

#[cfg(unix)]
#[tokio::test]
async fn mcp_stdio_cli_bridge_fails_when_disabled_and_serves_when_enabled() {
    use std::process::Stdio;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::process::Command;

    let bin = env!("CARGO_BIN_EXE_deskpane-gpui");
    let dir = tempfile::tempdir().unwrap();
    let store = ClientStoreData {
        client_id: "mac".into(),
        client_name: "Mac".into(),
        hosts: vec![PairedHostRecord {
            host_id: "host-cli".into(),
            host_name: "CliHost".into(),
            address: "127.0.0.1".into(),
            port: 39450,
            cert_fingerprint: "fp-cli".into(),
            auth_token: "tok-cli".into(),
            clipboard_enabled: false,
            selected_display_id: None,
            client_id: None,
            wake_interfaces: Vec::new(),
            power_capable: None,
        }],
    };
    let mcp = isolated_service(&dir, &store, None, Arc::new(UnavailableRemoteAppProvider));

    // 1. While MCP is disabled by default, --mcp-stdio fails cleanly without opening any GUI.
    let disabled_status = Command::new(bin)
        .args([
            "--mcp-stdio",
            "--agent",
            "cli-agent",
            "--socket",
            mcp.socket_path().to_str().unwrap(),
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .status()
        .await
        .unwrap();
    assert!(!disabled_status.success());

    // 2. Enable MCP, register & authorize cli-agent, and verify real stdio JSON-RPC bridge.
    mcp.set_enabled(true).unwrap();
    mcp.register_agent("cli-agent", "CLI Agent").unwrap();
    mcp.grant("cli-agent", "host-cli", McpAction::QueryDevices, GrantScope::Host)
        .unwrap();

    let mut child = Command::new(bin)
        .args([
            "--mcp-stdio",
            "--agent",
            "cli-agent",
            "--socket",
            mcp.socket_path().to_str().unwrap(),
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());

    stdin
        .write_all(
            b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{}}\n{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/call\",\"params\":{\"name\":\"list_devices\",\"arguments\":{}}}\n",
        )
        .await
        .unwrap();
    stdin.flush().await.unwrap();

    let mut line1 = String::new();
    let mut line2 = String::new();
    timeout(Duration::from_secs(5), stdout.read_line(&mut line1))
        .await
        .unwrap()
        .unwrap();
    timeout(Duration::from_secs(5), stdout.read_line(&mut line2))
        .await
        .unwrap()
        .unwrap();

    let r1: Value = serde_json::from_str(&line1).unwrap();
    let r2: Value = serde_json::from_str(&line2).unwrap();
    let list_resp = if r1["id"] == 2 { r1 } else { r2 };
    assert_eq!(list_resp["result"]["isError"], json!(false));
    assert_eq!(
        list_resp["result"]["structuredContent"]["devices"][0]["hostId"],
        json!("host-cli")
    );

    // Stop All terminates the stdio bridge cleanly.
    mcp.emergency_stop_all_async().await.unwrap();
    let exit = timeout(Duration::from_secs(5), child.wait())
        .await
        .expect("--mcp-stdio bridge should exit cleanly on Stop All")
        .unwrap();
    assert!(exit.success());
}

#[tokio::test]
async fn reopened_user_tab_shell_gets_fresh_session_id_and_mirror_after_high_sequence() {
    let dir = tempfile::tempdir().unwrap();
    let store = ClientStoreData {
        client_id: "mac".into(),
        client_name: "Mac".into(),
        hosts: vec![PairedHostRecord {
            host_id: "host-reopen".into(),
            host_name: "ReopenHost".into(),
            address: "127.0.0.1".into(),
            port: 39450,
            cert_fingerprint: "fp-reopen".into(),
            auth_token: "tok-reopen".into(),
            clipboard_enabled: false,
            selected_display_id: None,
            client_id: None,
            wake_interfaces: Vec::new(),
            power_capable: None,
        }],
    };
    let mcp = isolated_service(&dir, &store, None, Arc::new(UnavailableRemoteAppProvider));
    enable_mcp(&mcp);
    mcp.register_agent("agent-reopen", "Reopen Agent").unwrap();

    // First shell in tab 1 reaches high sequence 500 and exits with code 7.
    let sink1 = Arc::new(RecordingUserTabSink::default());
    let mirror1 = Arc::new(TerminalMirror::new(
        "tab:host-reopen:1:1".into(),
        "host-reopen".into(),
        TerminalOwner::UserTab,
        80,
        24,
    ));
    mirror1.set_status(TerminalSessionStatus::Online, 1, Some("remote-1".into()), None, None);
    mirror1.record_output(
        500,
        b"OLD_SHELL_OUTPUT_500\xf0\x9f",
        false,
        "OLD_SHELL_OUTPUT_500".into(),
        80,
        24,
    );
    mirror1.set_status(TerminalSessionStatus::Exited, 1, None, Some(7), None);
    mcp.sessions.register_user_terminal_with_mirror(
        mcp.sessions.pairing_for(&store.hosts[0], &store.client_id).unwrap(),
        Arc::clone(&mirror1),
        sink1,
    );

    mcp.grant(
        "agent-reopen",
        "host-reopen",
        McpAction::TerminalRead,
        GrantScope::Session {
            session_id: "tab:host-reopen:1:1".into(),
        },
    )
    .unwrap();

    // Reopen a fresh shell in the same tab -> fresh session ID and fresh mirror.
    let sink2 = Arc::new(RecordingUserTabSink::default());
    let mirror2 = Arc::new(TerminalMirror::new(
        "tab:host-reopen:1:2".into(),
        "host-reopen".into(),
        TerminalOwner::UserTab,
        80,
        24,
    ));
    mcp.sessions.replace_user_terminal(
        &mirror1,
        Arc::clone(&mirror2),
        sink2,
    );
    mcp.notify_terminal_closed("host-reopen", "tab:host-reopen:1:1");

    // Old shell grant does NOT apply to the new shell.
    let denied_new = mcp
        .dispatcher
        .call_tool(
            Some("agent-reopen"),
            "terminal_read",
            json!({ "host_id": "host-reopen", "session_id": "tab:host-reopen:1:2" }),
        )
        .await;
    assert!(is_tool_error(&denied_new));
    assert_eq!(reason_code(&denied_new), "permission_denied");

    // New shell comes online and emits seq=1.
    mirror2.set_status(TerminalSessionStatus::Online, 2, Some("remote-2".into()), None, None);
    mirror2.record_output(
        1,
        b"FRESH_SHELL_FIRST_LINE",
        false,
        "FRESH_SHELL_FIRST_LINE".into(),
        80,
        24,
    );

    mcp.grant(
        "agent-reopen",
        "host-reopen",
        McpAction::TerminalRead,
        GrantScope::Session {
            session_id: "tab:host-reopen:1:2".into(),
        },
    )
    .unwrap();
    let fresh = mcp
        .dispatcher
        .call_tool(
            Some("agent-reopen"),
            "terminal_read",
            json!({ "host_id": "host-reopen", "session_id": "tab:host-reopen:1:2" }),
        )
        .await;
    assert!(!is_tool_error(&fresh));
    let sc = &fresh["structuredContent"];
    assert_eq!(sc["outputSeq"], json!(1));
    assert_eq!(sc["status"], json!("online"));
    assert!(sc["exitCode"].is_null());
    assert_eq!(sc["visibleText"], json!("FRESH_SHELL_FIRST_LINE"));
    assert_eq!(sc["recentOutput"], json!("FRESH_SHELL_FIRST_LINE"));

    // Read up to a partial scalar, then fetch the completed text exactly once.
    for (seq, bytes, expected) in [
        (2u64, &b"tail \xe4\xb8"[..], "tail "),
        (3, &b"\xad\xf0\x9f"[..], "\u{4e2d}"),
        (4, &b"\x9a\x80!"[..], "\u{1f680}!"),
    ] {
        mirror2.record_output(seq, bytes, false, String::new(), 80, 24);
        let response = mcp
            .dispatcher
            .call_tool(
                Some("agent-reopen"),
                "terminal_read",
                json!({
                    "host_id": "host-reopen",
                    "session_id": "tab:host-reopen:1:2",
                    "after_seq": seq - 1
                }),
            )
            .await;
        assert_eq!(response["structuredContent"]["outputSeq"], seq);
        assert_eq!(response["structuredContent"]["recentOutput"], expected);
    }

    mcp.shutdown();
}

#[tokio::test]
async fn stop_all_completes_runtime_cleanup_and_preserves_user_tabs_on_policy_save_error() {
    let fixture = HostFixture::new();
    let host = fixture.listen().await;
    let dir = tempfile::tempdir().unwrap();
    let store = ClientStoreData {
        client_id: "mac".into(),
        client_name: "Mac".into(),
        hosts: vec![fixture.record("host-fail-save", host.local_addr.port(), "mac")],
    };
    let mcp = isolated_service(
        &dir,
        &store,
        Some(fixture.transport()),
        Arc::new(UnavailableRemoteAppProvider),
    );
    enable_mcp(&mcp);
    mcp.register_agent("agent-fs", "FS Agent").unwrap();
    mcp.grant(
        "agent-fs",
        "host-fail-save",
        McpAction::TerminalOpen,
        GrantScope::Host,
    )
    .unwrap();

    // Register a user-owned tab that must stay open after Stop All.
    let user_sink = Arc::new(RecordingUserTabSink::default());
    let user_mirror = Arc::new(TerminalMirror::new(
        "tab:host-fail-save:1:1".into(),
        "host-fail-save".into(),
        TerminalOwner::UserTab,
        100,
        30,
    ));
    user_mirror.set_status(TerminalSessionStatus::Online, 1, Some("u1".into()), None, None);
    mcp.sessions.register_user_terminal_with_mirror(
        mcp.sessions.pairing_for(&store.hosts[0], &store.client_id).unwrap(),
        Arc::clone(&user_mirror),
        user_sink.clone(),
    );
    mcp.grant(
        "agent-fs",
        "host-fail-save",
        McpAction::TerminalRead,
        GrantScope::Session {
            session_id: "tab:host-fail-save:1:1".into(),
        },
    )
    .unwrap();

    if !host_running_elevated_windows() {
        let opened = mcp
            .dispatcher
            .call_tool(
                Some("agent-fs"),
                "terminal_open",
                json!({ "host_id": "host-fail-save" }),
            )
            .await;
        assert!(!is_tool_error(&opened));
    }

    // Start an in-flight read against the user tab.
    let mcp_bg = Arc::clone(&mcp);
    let read_task = tokio::spawn(async move {
        mcp_bg
            .dispatcher
            .call_tool(
                Some("agent-fs"),
                "terminal_read",
                json!({
                    "host_id": "host-fail-save",
                    "session_id": "tab:host-fail-save:1:1",
                    "after_seq": 999,
                    "wait_ms": 8000
                }),
            )
            .await
    });
    timeout(Duration::from_secs(5), async {
        while mcp.activity.snapshot().active_operations.is_empty() {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();

    // Force policy persistence to fail by replacing mcp_policy.json with a directory.
    let policy_path = dir.path().join("mcp_policy.json");
    let _ = std::fs::remove_file(&policy_path);
    std::fs::create_dir(&policy_path).unwrap();

    let stop_result = mcp.emergency_stop_all_async().await;
    assert!(stop_result.is_err(), "persistence failure must be surfaced to caller");

    // Runtime cleanup MUST still have completed fully!
    assert!(!mcp.policy.is_enabled());
    assert!(mcp.policy.is_emergency_stopped());
    assert!(!mcp.is_listening());
    assert!(!mcp.socket_path().exists());

    let cancelled = timeout(Duration::from_secs(2), read_task)
        .await
        .expect("in-flight read must cancel even when policy save fails")
        .unwrap();
    assert!(is_tool_error(&cancelled));
    assert_eq!(reason_code(&cancelled), "emergency_stopped");

    let next = mcp
        .dispatcher
        .call_tool(
            Some("agent-fs"),
            "terminal_read",
            json!({ "host_id": "host-fail-save", "session_id": "tab:host-fail-save:1:1" }),
        )
        .await;
    assert!(is_tool_error(&next));
    assert_eq!(reason_code(&next), "emergency_stopped");

    fixture.until_no_shells().await;
    assert!(!user_sink.closed.load(Ordering::SeqCst));
}

#[tokio::test]
async fn concurrent_terminal_close_wakes_long_read_immediately() {
    let dir = tempfile::tempdir().unwrap();
    let store = ClientStoreData {
        client_id: "mac".into(),
        client_name: "Mac".into(),
        hosts: vec![PairedHostRecord {
            host_id: "host-wake".into(),
            host_name: "WakeHost".into(),
            address: "127.0.0.1".into(),
            port: 39450,
            cert_fingerprint: "fp-wake".into(),
            auth_token: "tok-wake".into(),
            clipboard_enabled: false,
            selected_display_id: None,
            client_id: None,
            wake_interfaces: Vec::new(),
            power_capable: None,
        }],
    };
    let mcp = isolated_service(&dir, &store, None, Arc::new(UnavailableRemoteAppProvider));
    enable_mcp(&mcp);
    mcp.register_agent("agent-wake", "Wake Agent").unwrap();

    let sink = Arc::new(RecordingUserTabSink::default());
    let mirror = Arc::new(TerminalMirror::new(
        "tab:host-wake:1:1".into(),
        "host-wake".into(),
        TerminalOwner::UserTab,
        80,
        24,
    ));
    mirror.set_status(TerminalSessionStatus::Online, 1, Some("w1".into()), None, None);
    mcp.sessions.register_user_terminal_with_mirror(
        mcp.sessions.pairing_for(&store.hosts[0], &store.client_id).unwrap(),
        Arc::clone(&mirror),
        sink,
    );

    mcp.grant(
        "agent-wake",
        "host-wake",
        McpAction::TerminalRead,
        GrantScope::Session {
            session_id: "tab:host-wake:1:1".into(),
        },
    )
    .unwrap();
    mcp.grant(
        "agent-wake",
        "host-wake",
        McpAction::TerminalClose,
        GrantScope::Session {
            session_id: "tab:host-wake:1:1".into(),
        },
    )
    .unwrap();

    let mcp_bg = Arc::clone(&mcp);
    let read_task = tokio::spawn(async move {
        mcp_bg
            .dispatcher
            .call_tool(
                Some("agent-wake"),
                "terminal_read",
                json!({
                    "host_id": "host-wake",
                    "session_id": "tab:host-wake:1:1",
                    "after_seq": 999,
                    "wait_ms": 8000
                }),
            )
            .await
    });

    timeout(Duration::from_secs(5), async {
        while mcp.activity.snapshot().active_operations.is_empty() {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();

    let start = tokio::time::Instant::now();
    let closed = mcp
        .dispatcher
        .call_tool(
            Some("agent-wake"),
            "terminal_close",
            json!({ "host_id": "host-wake", "session_id": "tab:host-wake:1:1" }),
        )
        .await;
    assert!(!is_tool_error(&closed));

    let read_res = timeout(Duration::from_secs(2), read_task)
        .await
        .expect("long read must wake immediately on concurrent close")
        .unwrap();
    assert!(start.elapsed() < Duration::from_secs(2));
    assert!(is_tool_error(&read_res));
    assert!(matches!(
        reason_code(&read_res),
        "session_closed" | "session_not_found"
    ));

    mcp.shutdown();
}

#[cfg(unix)]
#[tokio::test]
async fn piped_eof_drains_final_response_and_notifications_cancelled_aborts_open() {
    use std::process::Stdio;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::UnixStream;
    use tokio::process::Command;

    let dir = tempfile::tempdir().unwrap();
    // Accept TCP connections but never complete TLS/Welcome so terminal_open stays in flight.
    let hanging = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let hang_port = hanging.local_addr().unwrap().port();
    let _accept_task = tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((stream, _)) = hanging.accept().await {
            held.push(stream);
        }
    });

    let store = ClientStoreData {
        client_id: "mac".into(),
        client_name: "Mac".into(),
        hosts: vec![PairedHostRecord {
            host_id: "host-hang".into(),
            host_name: "HangHost".into(),
            address: "127.0.0.1".into(),
            port: hang_port,
            cert_fingerprint: "fp-hang".into(),
            auth_token: "tok-hang".into(),
            clipboard_enabled: false,
            selected_display_id: None,
            client_id: None,
            wake_interfaces: Vec::new(),
            power_capable: None,
        }],
    };
    let transport: Arc<dyn HostTransport> = Arc::new(DeskPaneTransport(IrohTransport::new(
        dir.path().join("client.key"),
    )));
    let mcp = isolated_service(
        &dir,
        &store,
        Some(transport),
        Arc::new(UnavailableRemoteAppProvider),
    );
    mcp.set_enabled(true).unwrap();
    mcp.register_agent("eof-agent", "EOF Agent").unwrap();
    mcp.grant("eof-agent", "host-hang", McpAction::QueryDevices, GrantScope::Host)
        .unwrap();
    mcp.grant("eof-agent", "host-hang", McpAction::TerminalOpen, GrantScope::Host)
        .unwrap();

    // 1. Piped EOF test via real --mcp-stdio binary: write 2 requests, close stdin immediately,
    //    and verify BOTH final JSON-RPC responses arrive before exit.
    let bin = env!("CARGO_BIN_EXE_deskpane-gpui");
    let mut child = Command::new(bin)
        .args([
            "--mcp-stdio",
            "--agent",
            "eof-agent",
            "--socket",
            mcp.socket_path().to_str().unwrap(),
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    {
        let mut stdin = child.stdin.take().unwrap();
        stdin
            .write_all(
                b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{}}\n{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/call\",\"params\":{\"name\":\"list_devices\",\"arguments\":{}}}\n",
            )
            .await
            .unwrap();
        stdin.flush().await.unwrap();
        // Dropping stdin immediately sends EOF.
    }
    let output = timeout(Duration::from_secs(5), child.wait_with_output())
        .await
        .expect("--mcp-stdio must drain final responses and exit on piped EOF")
        .unwrap();
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    let lines: Vec<Value> = stdout
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(lines.len(), 2, "expected both responses before EOF exit: {stdout}");
    assert!(lines.iter().any(|v| v["id"] == 2 && v["result"]["isError"] == json!(false)));

    // 2. Request-scoped cancellation via `notifications/cancelled` aborts hanging terminal_open.
    let stream = UnixStream::connect(mcp.socket_path()).await.unwrap();
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);
    write_half
        .write_all(
            b"{\"deskpaneMcpAgent\":\"eof-agent\"}\n{\"jsonrpc\":\"2.0\",\"id\":42,\"method\":\"tools/call\",\"params\":{\"name\":\"terminal_open\",\"arguments\":{\"host_id\":\"host-hang\"}}}\n",
        )
        .await
        .unwrap();
    write_half.flush().await.unwrap();

    timeout(Duration::from_secs(5), async {
        while !mcp
            .activity
            .snapshot()
            .active_operations
            .iter()
            .any(|op| op.request_id == Some(json!(42)))
        {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("terminal_open should register with request_id=42");

    let start = tokio::time::Instant::now();
    write_half
        .write_all(
            b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/cancelled\",\"params\":{\"requestId\":42}}\n",
        )
        .await
        .unwrap();
    write_half.flush().await.unwrap();

    let mut line = String::new();
    timeout(Duration::from_secs(2), reader.read_line(&mut line))
        .await
        .expect("cancelled terminal_open must reply immediately")
        .unwrap();
    assert!(start.elapsed() < Duration::from_secs(2));
    let resp: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(resp["id"], json!(42));
    assert_eq!(resp["result"]["isError"], json!(true));
    assert_eq!(
        resp["result"]["structuredContent"]["reasonCode"],
        json!("client_cancelled")
    );
    assert!(mcp.sessions.list_all_terminal_sessions_for_ui().is_empty());

    mcp.shutdown();
}

#[tokio::test]
async fn owner_reclamation_natural_exit_cleanup_and_remote_resize_wrapping() {
    let fixture = HostFixture::new();
    let host = fixture.listen().await;
    let dir = tempfile::tempdir().unwrap();
    let store = ClientStoreData {
        client_id: "mac".into(),
        client_name: "Mac".into(),
        hosts: vec![fixture.record("host-own", host.local_addr.port(), "mac")],
    };
    let mcp = isolated_service(
        &dir,
        &store,
        Some(fixture.transport()),
        Arc::new(UnavailableRemoteAppProvider),
    );
    enable_mcp(&mcp);
    mcp.register_agent("owner-agent", "Owner").unwrap();
    mcp.register_agent("other-agent", "Other").unwrap();
    let owner_open = mcp
        .grant("owner-agent", "host-own", McpAction::TerminalOpen, GrantScope::Host)
        .unwrap();
    mcp.grant("other-agent", "host-own", McpAction::TerminalOpen, GrantScope::Host)
        .unwrap();

    if host_running_elevated_windows() {
        mcp.shutdown();
        return;
    }

    // 1. owner-agent opens a terminal. Revoking owner-agent's TerminalOpen grant
    //    must immediately reclaim that shell even though other-agent still has TerminalOpen!
    let opened_1 = mcp
        .dispatcher
        .call_tool(
            Some("owner-agent"),
            "terminal_open",
            json!({ "host_id": "host-own" }),
        )
        .await;
    assert!(!is_tool_error(&opened_1));
    assert_eq!(mcp.sessions.list_all_terminal_sessions_for_ui().len(), 1);

    mcp.revoke_grant(&owner_open.grant_id).unwrap();
    assert!(
        mcp.sessions.list_all_terminal_sessions_for_ui().is_empty(),
        "revoking owner's last grant must immediately remove its MCP terminal"
    );
    fixture.until_no_shells().await;

    // 2. Open a second terminal, test remote resize wrapping, then natural `exit 0` cleanup.
    let opened_2 = mcp
        .dispatcher
        .call_tool(
            Some("other-agent"),
            "terminal_open",
            json!({ "host_id": "host-own", "cols": 80, "rows": 24 }),
        )
        .await;
    assert!(!is_tool_error(&opened_2));
    let sid_2 = opened_2["structuredContent"]["session"]["sessionId"]
        .as_str()
        .unwrap()
        .to_string();
    mcp.grant(
        "other-agent",
        "host-own",
        McpAction::TerminalRead,
        GrantScope::Session {
            session_id: sid_2.clone(),
        },
    )
    .unwrap();
    mcp.grant(
        "other-agent",
        "host-own",
        McpAction::TerminalWrite,
        GrantScope::Session {
            session_id: sid_2.clone(),
        },
    )
    .unwrap();

    // Resize to 24x10 and print a 36-char marker so it must wrap across lines at col 24.
    let resized = mcp
        .dispatcher
        .call_tool(
            Some("other-agent"),
            "terminal_write",
            json!({
                "host_id": "host-own",
                "session_id": sid_2,
                "resize": { "cols": 24, "rows": 10 },
                "text": shell_echo_cmd("WRAP_MARKER_AAAAAAAAAAAAAAAA", "BBBBBBBBBB"),
                "press_enter": true
            }),
        )
        .await;
    assert!(!is_tool_error(&resized));

    let mut wrapped_ok = false;
    let mut after_seq = 0u64;
    let deadline = tokio::time::Instant::now() + WAIT;
    while tokio::time::Instant::now() < deadline {
        let snap = mcp
            .dispatcher
            .call_tool(
                Some("other-agent"),
                "terminal_read",
                json!({
                    "host_id": "host-own",
                    "session_id": sid_2,
                    "after_seq": after_seq,
                    "wait_ms": 400
                }),
            )
            .await;
        assert!(!is_tool_error(&snap));
        let sc = &snap["structuredContent"];
        after_seq = sc["outputSeq"].as_u64().unwrap_or(after_seq);
        let cols = sc["cols"].as_u64().unwrap_or(0);
        let visible = sc["visibleText"].as_str().unwrap_or("");
        if cols == 24
            && visible.contains("WRAP_MARKER_")
            && visible.lines().all(|line| line.chars().count() <= 24)
        {
            wrapped_ok = true;
            break;
        }
    }
    assert!(wrapped_ok, "expected emulator dimensions and wrapping to match remote resize (24 cols)");

    // Natural `exit 0` removes the ended session from list_sessions and revokes session grants.
    let _ = mcp
        .dispatcher
        .call_tool(
            Some("other-agent"),
            "terminal_write",
            json!({
                "host_id": "host-own",
                "session_id": sid_2,
                "text": "exit 0",
                "press_enter": true
            }),
        )
        .await;
    fixture.until_no_shells().await;
    timeout(Duration::from_secs(5), async {
        while !mcp.sessions.list_all_terminal_sessions_for_ui().is_empty() {
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("naturally exited MCP terminal should be removed from session list");
    assert!(
        !mcp.policy.has_any_session_grant("host-own", &sid_2),
        "session grants should be revoked when the MCP shell exits"
    );

    mcp.shutdown();
}

struct QueuedUserTabSink {
    mirror: Mutex<Option<Arc<TerminalMirror>>>,
    queued_writes: Mutex<Vec<(Vec<u8>, Option<OutboundGuard>)>>,
    queued_resizes: Mutex<
        Vec<(
            u16,
            u16,
            Option<OutboundGuard>,
            Option<tokio::sync::oneshot::Sender<Result<(), TerminalOpError>>>,
        )>,
    >,
    queued_closes: Mutex<
        Vec<(
            Option<OutboundGuard>,
            Option<tokio::sync::oneshot::Sender<Result<(), TerminalOpError>>>,
        )>,
    >,
    executed_events: Mutex<Vec<String>>,
    executed_writes: Mutex<Vec<Vec<u8>>>,
    executed_close: AtomicBool,
    queue_notify: Notify,
}

impl Default for QueuedUserTabSink {
    fn default() -> Self {
        Self {
            mirror: Mutex::new(None),
            queued_writes: Mutex::new(Vec::new()),
            queued_resizes: Mutex::new(Vec::new()),
            queued_closes: Mutex::new(Vec::new()),
            executed_events: Mutex::new(Vec::new()),
            executed_writes: Mutex::new(Vec::new()),
            executed_close: AtomicBool::new(false),
            queue_notify: Notify::new(),
        }
    }
}

impl QueuedUserTabSink {
    fn attach_mirror(&self, mirror: Arc<TerminalMirror>) {
        *self.mirror.lock() = Some(mirror);
    }

    fn flush(&self) {
        for (cols, rows, guard, reply) in std::mem::take(&mut *self.queued_resizes.lock()) {
            let res = if guard.as_ref().is_none_or(|allow| allow()) {
                if let Some(mirror) = self.mirror.lock().as_ref() {
                    mirror.set_size(cols, rows);
                }
                self.executed_events
                    .lock()
                    .push(format!("resize({cols},{rows})"));
                Ok(())
            } else {
                Err(TerminalOpError::Cancelled(CancelReason::Revoked))
            };
            if let Some(tx) = reply {
                let _ = tx.send(res);
            }
        }
        for (bytes, guard) in std::mem::take(&mut *self.queued_writes.lock()) {
            if guard.as_ref().is_none_or(|allow| allow()) {
                self.executed_events
                    .lock()
                    .push(format!("write({})", String::from_utf8_lossy(&bytes)));
                self.executed_writes.lock().push(bytes);
            }
        }
        for (guard, reply) in std::mem::take(&mut *self.queued_closes.lock()) {
            let res = if guard.as_ref().is_none_or(|allow| allow()) {
                self.executed_close.store(true, Ordering::SeqCst);
                self.executed_events.lock().push("close".to_string());
                Ok(())
            } else {
                Err(TerminalOpError::Cancelled(CancelReason::Revoked))
            };
            if let Some(tx) = reply {
                let _ = tx.send(res);
            }
        }
    }
}

impl TerminalSink for QueuedUserTabSink {
    fn send_input(&self, bytes: &[u8]) -> Result<(), InputRejected> {
        self.queued_writes.lock().push((bytes.to_vec(), None));
        self.queue_notify.notify_waiters();
        Ok(())
    }

    fn send_input_guarded(
        &self,
        bytes: &[u8],
        allow: OutboundGuard,
    ) -> Result<(), InputRejected> {
        self.queued_writes.lock().push((bytes.to_vec(), Some(allow)));
        self.queue_notify.notify_waiters();
        Ok(())
    }

    fn resize(&self, cols: u16, rows: u16) {
        self.queued_resizes.lock().push((cols, rows, None, None));
        self.queue_notify.notify_waiters();
    }

    fn resize_guarded<'a>(
        &'a self,
        cols: u16,
        rows: u16,
        allow: OutboundGuard,
    ) -> TerminalSinkFuture<'a, Result<(), TerminalOpError>> {
        Box::pin(async move {
            let (tx, rx) = tokio::sync::oneshot::channel();
            self.queued_resizes
                .lock()
                .push((cols, rows, Some(allow), Some(tx)));
            self.queue_notify.notify_waiters();
            rx.await.unwrap_or(Err(TerminalOpError::SessionNotFound))
        })
    }

    fn close(&self) {
        self.queued_closes.lock().push((None, None));
        self.queue_notify.notify_waiters();
    }

    fn close_guarded<'a>(
        &'a self,
        allow: OutboundGuard,
    ) -> TerminalSinkFuture<'a, Result<(), TerminalOpError>> {
        Box::pin(async move {
            if !allow() {
                return Err(TerminalOpError::Cancelled(CancelReason::Revoked));
            }
            let (tx, rx) = tokio::sync::oneshot::channel();
            self.queued_closes.lock().push((Some(allow), Some(tx)));
            self.queue_notify.notify_waiters();
            rx.await.unwrap_or(Err(TerminalOpError::SessionNotFound))
        })
    }
}

#[tokio::test]
async fn queued_user_tab_actions_stay_cancelled_across_regrant_and_reenable_and_confirm_close() {
    let dir = tempfile::tempdir().unwrap();
    let store = ClientStoreData {
        client_id: "mac".into(),
        client_name: "Mac".into(),
        hosts: vec![PairedHostRecord {
            host_id: "host-q".into(),
            host_name: "QueueHost".into(),
            address: "127.0.0.1".into(),
            port: 39450,
            cert_fingerprint: "fp-q".into(),
            auth_token: "tok-q".into(),
            clipboard_enabled: false,
            selected_display_id: None,
            client_id: None,
            wake_interfaces: Vec::new(),
            power_capable: None,
        }],
    };
    let mcp = isolated_service(&dir, &store, None, Arc::new(UnavailableRemoteAppProvider));
    enable_mcp(&mcp);
    mcp.register_agent("agent-q", "Queue Agent").unwrap();

    let sink = Arc::new(QueuedUserTabSink::default());
    let mirror = Arc::new(TerminalMirror::new(
        "tab:host-q:1:1".into(),
        "host-q".into(),
        TerminalOwner::UserTab,
        80,
        24,
    ));
    mirror.set_status(TerminalSessionStatus::Online, 1, Some("q1".into()), None, None);
    mcp.sessions.register_user_terminal_with_mirror(
        mcp.sessions.pairing_for(&store.hosts[0], &store.client_id).unwrap(),
        Arc::clone(&mirror),
        sink.clone(),
    );

    let write_grant_1 = mcp
        .grant(
            "agent-q",
            "host-q",
            McpAction::TerminalWrite,
            GrantScope::Session {
                session_id: "tab:host-q:1:1".into(),
            },
        )
        .unwrap();

    // 1. Agent queues a write under grant G1; user also queues normal input.
    let w1 = mcp
        .dispatcher
        .call_tool(
            Some("agent-q"),
            "terminal_write",
            json!({
                "host_id": "host-q",
                "session_id": "tab:host-q:1:1",
                "text": "REVOKED_GRANT_G1",
                "press_enter": true
            }),
        )
        .await;
    assert!(!is_tool_error(&w1));
    sink.send_input(b"USER_OWN_INPUT_1\r").unwrap();

    // Revoke G1, then IMMEDIATELY re-grant a brand-new G2 BEFORE draining the queue!
    mcp.revoke_grant(&write_grant_1.grant_id).unwrap();
    let _write_grant_2 = mcp
        .grant(
            "agent-q",
            "host-q",
            McpAction::TerminalWrite,
            GrantScope::Session {
                session_id: "tab:host-q:1:1".into(),
            },
        )
        .unwrap();

    // 2. Agent queues a second write under service epoch 1, then Stop All + re-enable (epoch 2)
    //    BEFORE draining the queue!
    let w2 = mcp
        .dispatcher
        .call_tool(
            Some("agent-q"),
            "terminal_write",
            json!({
                "host_id": "host-q",
                "session_id": "tab:host-q:1:1",
                "text": "STOPPED_EPOCH_1",
                "press_enter": true
            }),
        )
        .await;
    assert!(!is_tool_error(&w2));
    sink.send_input(b"USER_OWN_INPUT_2\r").unwrap();

    mcp.emergency_stop_all_async().await.unwrap();
    enable_mcp(&mcp);

    // Drain the queue: NEITHER G1's write NOR epoch-1's write may replay,
    // while BOTH of the user's own inputs MUST pass!
    sink.flush();
    assert_eq!(
        sink.executed_writes.lock().clone(),
        vec![b"USER_OWN_INPUT_1\r".to_vec(), b"USER_OWN_INPUT_2\r".to_vec()]
    );
    assert!(!sink.executed_close.load(Ordering::SeqCst));

    // 3. Ordinary authorized close on a queued user tab MUST wait for UI confirmation
    //    before finalizing cleanup and returning `closed: true`!
    mcp.grant(
        "agent-q",
        "host-q",
        McpAction::TerminalClose,
        GrantScope::Session {
            session_id: "tab:host-q:1:1".into(),
        },
    )
    .unwrap();
    let mcp_bg = Arc::clone(&mcp);
    let close_task = tokio::spawn(async move {
        mcp_bg
            .dispatcher
            .call_tool(
                Some("agent-q"),
                "terminal_close",
                json!({ "host_id": "host-q", "session_id": "tab:host-q:1:1" }),
            )
            .await
    });

    // Wait until the close command is queued on the UI sink.
    timeout(Duration::from_secs(5), async {
        while sink.queued_closes.lock().is_empty() {
            sink.queue_notify.notified().await;
        }
    })
    .await
    .unwrap();

    // Before UI drains, close_task MUST still be waiting and tab not yet closed!
    assert!(!close_task.is_finished());
    assert!(!sink.executed_close.load(Ordering::SeqCst));

    // UI processes the close -> confirms actual closure -> MCP returns closed: true!
    sink.flush();
    let close_res = timeout(Duration::from_secs(2), close_task)
        .await
        .expect("terminal_close must complete once UI confirms")
        .unwrap();
    assert!(!is_tool_error(&close_res), "ordinary close failed: {close_res}");
    assert_eq!(close_res["structuredContent"]["closed"], json!(true));
    assert!(sink.executed_close.load(Ordering::SeqCst));
    assert!(
        !mcp.policy.has_any_session_grant("host-q", "tab:host-q:1:1"),
        "session grants must be revoked after UI confirms close"
    );

    mcp.shutdown();
}

#[tokio::test]
async fn delayed_ui_resize_updates_mirror_only_after_accept_and_preserves_order_and_cancel() {
    let dir = tempfile::tempdir().unwrap();
    let store = ClientStoreData {
        client_id: "mac".into(),
        client_name: "Mac".into(),
        hosts: vec![PairedHostRecord {
            host_id: "host-rsz".into(),
            host_name: "ResizeHost".into(),
            address: "127.0.0.1".into(),
            port: 39450,
            cert_fingerprint: "fp-rsz".into(),
            auth_token: "tok-rsz".into(),
            clipboard_enabled: false,
            selected_display_id: None,
            client_id: None,
            wake_interfaces: Vec::new(),
            power_capable: None,
        }],
    };
    let mcp = isolated_service(&dir, &store, None, Arc::new(UnavailableRemoteAppProvider));
    enable_mcp(&mcp);
    mcp.register_agent("agent-rsz", "Resize Agent").unwrap();

    let sink = Arc::new(QueuedUserTabSink::default());
    let mirror = Arc::new(TerminalMirror::new(
        "tab:host-rsz:1:1".into(),
        "host-rsz".into(),
        TerminalOwner::UserTab,
        80,
        24,
    ));
    sink.attach_mirror(Arc::clone(&mirror));
    mirror.set_status(TerminalSessionStatus::Online, 1, Some("r1".into()), None, None);
    mcp.sessions.register_user_terminal_with_mirror(
        mcp.sessions.pairing_for(&store.hosts[0], &store.client_id).unwrap(),
        Arc::clone(&mirror),
        sink.clone(),
    );

    let write_grant = mcp
        .grant(
            "agent-rsz",
            "host-rsz",
            McpAction::TerminalWrite,
            GrantScope::Session {
                session_id: "tab:host-rsz:1:1".into(),
            },
        )
        .unwrap();

    // 1. Delayed UI resize + text: mirror stays at (80,24) and text is NOT sent until UI accepts resize.
    let mcp_bg = Arc::clone(&mcp);
    let write_task = tokio::spawn(async move {
        mcp_bg
            .dispatcher
            .call_tool(
                Some("agent-rsz"),
                "terminal_write",
                json!({
                    "host_id": "host-rsz",
                    "session_id": "tab:host-rsz:1:1",
                    "resize": { "cols": 30, "rows": 12 },
                    "text": "HELLO"
                }),
            )
            .await
    });

    timeout(Duration::from_secs(5), async {
        while sink.queued_resizes.lock().is_empty() {
            sink.queue_notify.notified().await;
        }
    })
    .await
    .unwrap();

    assert_eq!(mirror.snapshot(None).cols, 80);
    assert_eq!(mirror.snapshot(None).rows, 24);
    assert!(sink.queued_writes.lock().is_empty(), "text must wait for resize confirmation");

    // UI accepts resize -> write proceeds -> flush write -> verify strict resize-before-text ordering!
    sink.flush();
    let res = timeout(Duration::from_secs(2), write_task).await.unwrap().unwrap();
    assert!(!is_tool_error(&res));
    sink.flush();
    assert_eq!(mirror.snapshot(None).cols, 30);
    assert_eq!(mirror.snapshot(None).rows, 12);
    assert_eq!(
        sink.executed_events.lock().clone(),
        vec!["resize(30,12)".to_string(), "write(HELLO)".to_string()]
    );

    // 2. Cancelled resize before UI accepts: mirror stays at (30,12) and text is never written!
    let mcp_bg2 = Arc::clone(&mcp);
    let cancelled_task = tokio::spawn(async move {
        mcp_bg2
            .dispatcher
            .call_tool(
                Some("agent-rsz"),
                "terminal_write",
                json!({
                    "host_id": "host-rsz",
                    "session_id": "tab:host-rsz:1:1",
                    "resize": { "cols": 55, "rows": 18 },
                    "text": "NEVER"
                }),
            )
            .await
    });

    timeout(Duration::from_secs(5), async {
        while sink.queued_resizes.lock().is_empty() {
            sink.queue_notify.notified().await;
        }
    })
    .await
    .unwrap();

    mcp.revoke_grant(&write_grant.grant_id).unwrap();
    sink.flush();
    let cancelled = timeout(Duration::from_secs(2), cancelled_task)
        .await
        .unwrap()
        .unwrap();
    assert!(is_tool_error(&cancelled));
    assert_eq!(mirror.snapshot(None).cols, 30);
    assert_eq!(mirror.snapshot(None).rows, 12);
    assert!(
        !sink
            .executed_events
            .lock()
            .iter()
            .any(|e| e.contains("NEVER") || e.contains("55"))
    );

    mcp.shutdown();
}

#[cfg(unix)]
#[tokio::test]
async fn immediate_cancellation_without_waiting_for_registration_aborts_in_receive_order() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::UnixStream;

    let dir = tempfile::tempdir().unwrap();
    let hanging = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let hang_port = hanging.local_addr().unwrap().port();
    let _accept_task = tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((stream, _)) = hanging.accept().await {
            held.push(stream);
        }
    });

    let store = ClientStoreData {
        client_id: "mac".into(),
        client_name: "Mac".into(),
        hosts: vec![PairedHostRecord {
            host_id: "host-imm".into(),
            host_name: "ImmHost".into(),
            address: "127.0.0.1".into(),
            port: hang_port,
            cert_fingerprint: "fp-imm".into(),
            auth_token: "tok-imm".into(),
            clipboard_enabled: false,
            selected_display_id: None,
            client_id: None,
            wake_interfaces: Vec::new(),
            power_capable: None,
        }],
    };
    let transport: Arc<dyn HostTransport> = Arc::new(DeskPaneTransport(IrohTransport::new(
        dir.path().join("client.key"),
    )));
    let mcp = isolated_service(
        &dir,
        &store,
        Some(transport),
        Arc::new(UnavailableRemoteAppProvider),
    );
    mcp.set_enabled(true).unwrap();
    mcp.register_agent("imm-agent", "Imm Agent").unwrap();
    mcp.grant("imm-agent", "host-imm", McpAction::TerminalOpen, GrantScope::Host)
        .unwrap();

    // Send handshake + terminal_open(id=77) + notifications/cancelled(requestId=77)
    // in ONE single write with ZERO sleep or wait for registration.
    let stream = UnixStream::connect(mcp.socket_path()).await.unwrap();
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);
    let burst = concat!(
        "{\"deskpaneMcpAgent\":\"imm-agent\"}\n",
        "{\"jsonrpc\":\"2.0\",\"id\":77,\"method\":\"tools/call\",\"params\":{\"name\":\"terminal_open\",\"arguments\":{\"host_id\":\"host-imm\"}}}\n",
        "{\"jsonrpc\":\"2.0\",\"method\":\"notifications/cancelled\",\"params\":{\"requestId\":77}}\n"
    );
    write_half.write_all(burst.as_bytes()).await.unwrap();
    write_half.flush().await.unwrap();

    let mut line = String::new();
    let start = tokio::time::Instant::now();
    timeout(Duration::from_secs(2), reader.read_line(&mut line))
        .await
        .expect("immediate cancel in same burst must not be lost")
        .unwrap();
    assert!(start.elapsed() < Duration::from_secs(2));
    let resp: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(resp["id"], json!(77));
    assert_eq!(resp["result"]["isError"], json!(true));
    assert_eq!(
        resp["result"]["structuredContent"]["reasonCode"],
        json!("client_cancelled")
    );
    assert!(mcp.sessions.list_all_terminal_sessions_for_ui().is_empty());

    mcp.shutdown();
}

#[tokio::test]
async fn concurrent_requests_record_exactly_one_audit_outcome_per_request() {
    let dir = tempfile::tempdir().unwrap();
    let store = ClientStoreData {
        client_id: "mac".into(),
        client_name: "Mac".into(),
        hosts: vec![PairedHostRecord {
            host_id: "host-conc".into(),
            host_name: "ConcHost".into(),
            address: "127.0.0.1".into(),
            port: 39450,
            cert_fingerprint: "fp-conc".into(),
            auth_token: "tok-conc".into(),
            clipboard_enabled: false,
            selected_display_id: None,
            client_id: None,
            wake_interfaces: Vec::new(),
            power_capable: None,
        }],
    };
    let mcp = isolated_service(&dir, &store, None, Arc::new(UnavailableRemoteAppProvider));
    enable_mcp(&mcp);
    mcp.register_agent("conc-agent", "Conc Agent").unwrap();
    mcp.grant("conc-agent", "host-conc", McpAction::QueryDevices, GrantScope::Host)
        .unwrap();

    let before = mcp.audit.recent(200).len();
    let mut set = tokio::task::JoinSet::new();
    for i in 0..20usize {
        let mcp = Arc::clone(&mcp);
        set.spawn(async move {
            match i % 4 {
                0 => mcp
                    .dispatcher
                    .call_tool(Some("conc-agent"), "list_devices", json!({}))
                    .await,
                1 => mcp
                    .dispatcher
                    .call_tool(
                        Some("conc-agent"),
                        "terminal_write",
                        json!({ "host_id": "host-conc", "session_id": "s1" }),
                    )
                    .await,
                2 => mcp
                    .dispatcher
                    .call_tool(
                        Some("conc-agent"),
                        "terminal_write",
                        json!({ "host_id": "host-conc", "session_id": "s1", "text": "x" }),
                    )
                    .await,
                _ => mcp
                    .dispatcher
                    .call_tool(Some("conc-agent"), "not_a_tool", json!({}))
                    .await,
            }
        });
    }
    while let Some(res) = set.join_next().await {
        res.unwrap();
    }

    let records = mcp.audit.recent(200);
    let added = records.len() - before;
    assert_eq!(added, 20, "each concurrent request must emit exactly one audit record");
    let new_records = &records[..20];
    assert_eq!(
        new_records
            .iter()
            .filter(|r| r.reason_code == "ok")
            .count(),
        5
    );
    assert_eq!(
        new_records
            .iter()
            .filter(|r| r.reason_code == "invalid_arguments")
            .count(),
        5
    );
    assert_eq!(
        new_records
            .iter()
            .filter(|r| r.reason_code == "permission_denied")
            .count(),
        5
    );
    assert_eq!(
        new_records
            .iter()
            .filter(|r| r.reason_code == "unknown_tool")
            .count(),
        5
    );

    // Every line written to disk under concurrency must be a single valid,
    // non-interleaved JSON AuditRecord with matching outcome counts.
    let disk_text = std::fs::read_to_string(dir.path().join("mcp_audit.jsonl")).unwrap();
    let disk_records: Vec<deskpane_gpui::mcp::audit::AuditRecord> = disk_text
        .lines()
        .map(|line| {
            serde_json::from_str(line)
                .unwrap_or_else(|err| panic!("corrupt/interleaved JSONL audit line `{line}`: {err}"))
        })
        .collect();
    assert_eq!(disk_records.len(), records.len());
    let disk_tail = &disk_records[before..];
    assert_eq!(disk_tail.len(), 20);
    assert_eq!(disk_tail.iter().filter(|r| r.reason_code == "ok").count(), 5);
    assert_eq!(
        disk_tail
            .iter()
            .filter(|r| r.reason_code == "invalid_arguments")
            .count(),
        5
    );
    assert_eq!(
        disk_tail
            .iter()
            .filter(|r| r.reason_code == "permission_denied")
            .count(),
        5
    );
    assert_eq!(
        disk_tail
            .iter()
            .filter(|r| r.reason_code == "unknown_tool")
            .count(),
        5
    );

    mcp.shutdown();
}

#[cfg(unix)]
#[tokio::test]
async fn failed_enable_rolls_back_policy_and_preserves_emergency_stop_state() {
    let dir = tempfile::tempdir().unwrap();
    let store = ClientStoreData {
        client_id: "mac".into(),
        client_name: "Mac".into(),
        hosts: vec![],
    };
    let mcp = isolated_service(&dir, &store, None, Arc::new(UnavailableRemoteAppProvider));
    mcp.set_enabled(true).unwrap();
    mcp.emergency_stop_all_async().await.unwrap();
    assert!(mcp.policy.is_emergency_stopped());
    assert!(!mcp.policy.is_enabled());

    // Block policy persistence so set_enabled(true) must fail and roll back cleanly.
    let policy_path = dir.path().join("mcp_policy.json");
    let _ = std::fs::remove_file(&policy_path);
    std::fs::create_dir(&policy_path).unwrap();

    assert!(mcp.set_enabled(true).is_err());
    assert!(!mcp.is_listening(), "listener must be stopped when enable rolls back");
    assert!(!mcp.socket_path().exists(), "socket file must not remain after failed enable");
    assert!(!mcp.policy.is_enabled(), "policy must remain disabled after failed enable");
    assert!(
        mcp.policy.is_emergency_stopped(),
        "prior emergency_stopped latch must be preserved on rollback"
    );
}

#[tokio::test]
async fn audit_records_all_methods_invalid_args_and_paused_desktop_control_state() {
    let dir = tempfile::tempdir().unwrap();
    let store = ClientStoreData {
        client_id: "mac".into(),
        client_name: "Mac".into(),
        hosts: vec![PairedHostRecord {
            host_id: "host-aud".into(),
            host_name: "AuditHost".into(),
            address: "127.0.0.1".into(),
            port: 39450,
            cert_fingerprint: "fp-aud".into(),
            auth_token: "tok-aud".into(),
            clipboard_enabled: false,
            selected_display_id: None,
            client_id: None,
            wake_interfaces: Vec::new(),
            power_capable: None,
        }],
    };
    let mcp = isolated_service(&dir, &store, None, Arc::new(UnavailableRemoteAppProvider));
    enable_mcp(&mcp);
    mcp.register_agent("agent-aud", "Audit Agent").unwrap();
    mcp.grant("agent-aud", "host-aud", McpAction::QuerySessions, GrantScope::Host)
        .unwrap();

    // Desktop with desired=Controlling but host control paused must report "paused".
    let effective_paused = ControlState::effective(ControlState::Controlling, true, true, false);
    assert_eq!(effective_paused, ControlState::Paused);
    mcp.set_desktop_session(Some(DesktopSessionSnapshot {
        pairing_generation: mcp.sessions.pairing_for(&store.hosts[0], &store.client_id).unwrap(),
        host_id: "host-aud".into(),
        control_state: effective_paused,
    }));
    let sessions = mcp
        .dispatcher
        .call_tool(
            Some("agent-aud"),
            "list_sessions",
            json!({ "host_id": "host-aud" }),
        )
        .await;
    assert!(!is_tool_error(&sessions));
    assert_eq!(
        sessions["structuredContent"]["sessions"][0]["status"],
        json!("paused")
    );

    // Every JSON-RPC method (ping, tools/list, notifications/cancelled, unknown method,
    // and invalid_arguments on terminal_write) must increment the audit log without leaking args.
    let count_before = mcp.audit.recent(200).len();
    let _ = mcp
        .dispatcher
        .handle_request(
            Some("agent-aud"),
            JsonRpcRequest {
                jsonrpc: Some("2.0".into()),
                id: Some(json!(10)),
                method: "ping".into(),
                params: json!({}),
            },
        )
        .await;
    let _ = mcp
        .dispatcher
        .handle_request(
            Some("agent-aud"),
            JsonRpcRequest {
                jsonrpc: Some("2.0".into()),
                id: Some(json!(11)),
                method: "tools/list".into(),
                params: json!({}),
            },
        )
        .await;
    let _ = mcp
        .dispatcher
        .handle_request(
            Some("agent-aud"),
            JsonRpcRequest {
                jsonrpc: Some("2.0".into()),
                id: None,
                method: "notifications/cancelled".into(),
                params: json!({ "requestId": 999 }),
            },
        )
        .await;
    let _ = mcp
        .dispatcher
        .handle_request(
            Some("agent-aud"),
            JsonRpcRequest {
                jsonrpc: Some("2.0".into()),
                id: Some(json!(12)),
                method: "no_such_method".into(),
                params: json!({}),
            },
        )
        .await;
    let invalid = mcp
        .dispatcher
        .call_tool(
            Some("agent-aud"),
            "terminal_write",
            json!({
                "host_id": "host-aud",
                "session_id": "tab:host-aud:1:1",
                "extra_secret": "INVALID_ARG_CANARY_88421"
            }),
        )
        .await;
    assert!(is_tool_error(&invalid));
    assert_eq!(reason_code(&invalid), "invalid_arguments");

    let count_after = mcp.audit.recent(200).len();
    assert!(
        count_after >= count_before + 5,
        "expected audit records for ping, tools/list, cancel, unknown method, and invalid_arguments"
    );
    #[cfg(unix)]
    {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        use tokio::net::UnixStream;

        let mut stream = UnixStream::connect(mcp.socket_path()).await.unwrap();
        let (read_half, mut write_half) = stream.split();
        let mut reader = BufReader::new(read_half);
        write_half
            .write_all(b"{\"deskpaneMcpAgent\":\"agent-aud\"}\n{MALFORMED_SECRET_CANARY_99102\n")
            .await
            .unwrap();
        write_half.flush().await.unwrap();
        let mut err_line = String::new();
        timeout(Duration::from_secs(2), reader.read_line(&mut err_line))
            .await
            .unwrap()
            .unwrap();
        let err_json: Value = serde_json::from_str(&err_line).unwrap();
        assert_eq!(err_json["error"]["code"], json!(-32700));
        assert!(
            mcp.audit
                .recent(10)
                .iter()
                .any(|r| r.reason_code == "parse_error"),
            "JSON parse error over local IPC must be recorded in audit log"
        );
    }
    let audit_text = std::fs::read_to_string(dir.path().join("mcp_audit.jsonl")).unwrap();
    assert!(!audit_text.contains("INVALID_ARG_CANARY_88421"));
    assert!(!audit_text.contains("MALFORMED_SECRET_CANARY_99102"));

    mcp.shutdown();
}

#[cfg(unix)]
#[tokio::test]
async fn ipc_completed_write_delivers_queued_input_while_revoke_still_blocks() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::UnixStream;

    let dir = tempfile::tempdir().unwrap();
    let store = ClientStoreData {
        client_id: "mac".into(),
        client_name: "Mac".into(),
        hosts: vec![PairedHostRecord {
            host_id: "host-ipc-w".into(),
            host_name: "IpcWriteHost".into(),
            address: "127.0.0.1".into(),
            port: 39450,
            cert_fingerprint: "fp-ipc-w".into(),
            auth_token: "tok-ipc-w".into(),
            clipboard_enabled: false,
            selected_display_id: None,
            client_id: None,
            wake_interfaces: Vec::new(),
            power_capable: None,
        }],
    };
    let mcp = isolated_service(&dir, &store, None, Arc::new(UnavailableRemoteAppProvider));
    mcp.set_enabled(true).unwrap();
    mcp.register_agent("ipc-w-agent", "IPC Write Agent").unwrap();

    let sink = Arc::new(QueuedUserTabSink::default());
    let mirror = Arc::new(TerminalMirror::new(
        "tab:host-ipc-w:1:1".into(),
        "host-ipc-w".into(),
        TerminalOwner::UserTab,
        80,
        24,
    ));
    sink.attach_mirror(Arc::clone(&mirror));
    mirror.set_status(TerminalSessionStatus::Online, 1, Some("iw1".into()), None, None);
    mcp.sessions.register_user_terminal_with_mirror(
        mcp.sessions.pairing_for(&store.hosts[0], &store.client_id).unwrap(),
        Arc::clone(&mirror),
        sink.clone(),
    );

    let grant = mcp
        .grant(
            "ipc-w-agent",
            "host-ipc-w",
            McpAction::TerminalWrite,
            GrantScope::Session {
                session_id: "tab:host-ipc-w:1:1".into(),
            },
        )
        .unwrap();

    let stream = UnixStream::connect(mcp.socket_path()).await.unwrap();
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);

    // 1. Send a real IPC terminal_write whose JSON-RPC response returns BEFORE
    //    the terminal queue drains; dropping RequestRegistration must NOT cancel it.
    let req1 = concat!(
        "{\"deskpaneMcpAgent\":\"ipc-w-agent\"}\n",
        "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/call\",\"params\":{\"name\":\"terminal_write\",\"arguments\":{\"host_id\":\"host-ipc-w\",\"session_id\":\"tab:host-ipc-w:1:1\",\"text\":\"ACKED_BEFORE_DRAIN_12345\",\"press_enter\":true}}}\n"
    );
    write_half.write_all(req1.as_bytes()).await.unwrap();
    write_half.flush().await.unwrap();

    let mut line = String::new();
    timeout(Duration::from_secs(2), reader.read_line(&mut line))
        .await
        .unwrap()
        .unwrap();
    let resp1: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(resp1["result"]["isError"], json!(false));
    assert!(resp1["result"]["structuredContent"]["bytesWritten"].as_u64().unwrap() > 0);

    // Allow the IPC handler task to fully complete and drop its RequestRegistration
    // and OperationGuard BEFORE draining the queued terminal frames.
    tokio::time::sleep(Duration::from_millis(50)).await;
    sink.flush();
    assert_eq!(
        sink.executed_writes.lock().clone(),
        vec![b"ACKED_BEFORE_DRAIN_12345\r".to_vec()],
        "normal IPC request completion must not discard already-acknowledged queued input"
    );

    // 2. Send a second write over IPC, then REVOKE the grant before draining;
    //    grant revocation must still discard queued frames immediately.
    let req2 = "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/call\",\"params\":{\"name\":\"terminal_write\",\"arguments\":{\"host_id\":\"host-ipc-w\",\"session_id\":\"tab:host-ipc-w:1:1\",\"text\":\"REVOKED_BEFORE_DRAIN\",\"press_enter\":true}}}\n";
    write_half.write_all(req2.as_bytes()).await.unwrap();
    write_half.flush().await.unwrap();
    line.clear();
    timeout(Duration::from_secs(2), reader.read_line(&mut line))
        .await
        .unwrap()
        .unwrap();
    let resp2: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(resp2["result"]["isError"], json!(false));

    mcp.revoke_grant(&grant.grant_id).unwrap();
    sink.flush();
    assert_eq!(
        sink.executed_writes.lock().clone(),
        vec![b"ACKED_BEFORE_DRAIN_12345\r".to_vec()],
        "explicit grant revocation must still discard queued frames"
    );

    // 3. Real loopback PTY over the real Unix socket: 8 consecutive IPC writes
    //    plus a direct-call control on the same PTY must all produce both
    //    terminal output AND marker lines in an isolated temp file.
    if !host_running_elevated_windows() {
        let host = HostFixture::new();
        let server = host.listen().await;
        let pty_dir = tempfile::tempdir().unwrap();
        let marker_file = pty_dir.path().join("markers.txt");
        let pty_store = ClientStoreData {
            client_id: "mac".into(),
            client_name: "Mac".into(),
            hosts: vec![host.record("host-pty-ipc", server.local_addr.port(), "mac")],
        };
        let pty_mcp = isolated_service(
            &pty_dir,
            &pty_store,
            Some(host.transport()),
            Arc::new(UnavailableRemoteAppProvider),
        );
        pty_mcp.set_enabled(true).unwrap();
        pty_mcp.register_agent("pty-ipc-agent", "PTY IPC Agent").unwrap();
        pty_mcp
            .grant(
                "pty-ipc-agent",
                "host-pty-ipc",
                McpAction::TerminalOpen,
                GrantScope::Host,
            )
            .unwrap();

        let pty_stream = UnixStream::connect(pty_mcp.socket_path()).await.unwrap();
        let (p_read, mut p_write) = pty_stream.into_split();
        let mut p_reader = BufReader::new(p_read);
        p_write
            .write_all(b"{\"deskpaneMcpAgent\":\"pty-ipc-agent\"}\n")
            .await
            .unwrap();

        // Open real PTY via IPC
        let open_req = json!({
            "jsonrpc": "2.0",
            "id": 100,
            "method": "tools/call",
            "params": { "name": "terminal_open", "arguments": { "host_id": "host-pty-ipc" } }
        });
        p_write
            .write_all(format!("{open_req}\n").as_bytes())
            .await
            .unwrap();
        p_write.flush().await.unwrap();
        let mut p_line = String::new();
        timeout(Duration::from_secs(10), p_reader.read_line(&mut p_line))
            .await
            .unwrap()
            .unwrap();
        let open_resp: Value = serde_json::from_str(&p_line).unwrap();
        assert_eq!(open_resp["result"]["isError"], json!(false));
        let sid = open_resp["result"]["structuredContent"]["session"]["sessionId"]
            .as_str()
            .unwrap()
            .to_string();

        for action in [
            McpAction::TerminalRead,
            McpAction::TerminalWrite,
            McpAction::TerminalClose,
        ] {
            pty_mcp
                .grant(
                    "pty-ipc-agent",
                    "host-pty-ipc",
                    action,
                    GrantScope::Session {
                        session_id: sid.clone(),
                    },
                )
                .unwrap();
        }

        // Send 8 consecutive terminal_write calls over the real Unix socket.
        for i in 1..=8u32 {
            let cmd = format!(
                "printf 'IPC_MK_%s\\n' '{i}' | tee -a '{}'",
                marker_file.display()
            );
            let req = json!({
                "jsonrpc": "2.0",
                "id": 100 + i,
                "method": "tools/call",
                "params": {
                    "name": "terminal_write",
                    "arguments": {
                        "host_id": "host-pty-ipc",
                        "session_id": sid,
                        "text": cmd,
                        "press_enter": true
                    }
                }
            });
            p_write
                .write_all(format!("{req}\n").as_bytes())
                .await
                .unwrap();
            p_write.flush().await.unwrap();
            p_line.clear();
            timeout(Duration::from_secs(5), p_reader.read_line(&mut p_line))
                .await
                .unwrap()
                .unwrap();
            let resp: Value = serde_json::from_str(&p_line).unwrap();
            assert_eq!(resp["result"]["isError"], json!(false), "write {i} failed: {resp}");
            assert!(resp["result"]["structuredContent"]["bytesWritten"].as_u64().unwrap() > 0);
        }

        // Direct dispatcher control write on the same PTY.
        let ctrl_cmd = format!(
            "printf 'DIRECT_CTRL_%s\\n' 'OK' | tee -a '{}'",
            marker_file.display()
        );
        let ctrl_resp = pty_mcp
            .dispatcher
            .call_tool(
                Some("pty-ipc-agent"),
                "terminal_write",
                json!({
                    "host_id": "host-pty-ipc",
                    "session_id": sid,
                    "text": ctrl_cmd,
                    "press_enter": true
                }),
            )
            .await;
        assert!(!is_tool_error(&ctrl_resp));

        // The shell can finish every tee before the last PTY frames reach
        // the mirror. Check execution and observation independently, within
        // one deadline. Acknowledgement or a command echo alone cannot pass.
        let markers: Vec<_> = (1..=8)
            .map(|i| format!("IPC_MK_{i}"))
            .chain(std::iter::once("DIRECT_CTRL_OK".to_string()))
            .collect();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
        loop {
            let content = std::fs::read_to_string(&marker_file).unwrap_or_default();
            if content.lines().eq(markers.iter().map(String::as_str)) {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "expected all nine commands to execute once in order, got {content:?}"
            );
            sleep(Duration::from_millis(25)).await;
        }

        let mut after = 0;
        let mut recent = String::new();
        let observed = tokio::time::timeout_at(deadline, async {
            while !markers.iter().all(|marker| recent.contains(marker)) {
                let response = pty_mcp
                    .dispatcher
                    .call_tool(
                        Some("pty-ipc-agent"),
                        "terminal_read",
                        json!({
                            "host_id": "host-pty-ipc",
                            "session_id": sid,
                            "after_seq": after,
                            "wait_ms": 500
                        }),
                    )
                    .await;
                assert!(!is_tool_error(&response), "{response}");
                let snapshot = &response["structuredContent"];
                assert_eq!(snapshot["truncated"], false);
                after = snapshot["outputSeq"].as_u64().unwrap();
                recent.push_str(snapshot["recentOutput"].as_str().unwrap());
            }
        })
        .await;
        let missing: Vec<_> = markers.iter().filter(|m| !recent.contains(*m)).collect();
        assert!(
            observed.is_ok() && missing.is_empty(),
            "commands executed but PTY output missing {missing:?} at sequence {after}"
        );

        let close_resp = pty_mcp
            .dispatcher
            .call_tool(
                Some("pty-ipc-agent"),
                "terminal_close",
                json!({ "host_id": "host-pty-ipc", "session_id": sid }),
            )
            .await;
        assert!(!is_tool_error(&close_resp));
        assert_eq!(close_resp["structuredContent"]["closed"], json!(true));
        pty_mcp.shutdown();
    }

    mcp.shutdown();
}

struct FailWriteStream {
    inner: deskpane_gpui::transport::BoxedHostStream,
    fail_writes: Arc<AtomicBool>,
}

impl tokio::io::AsyncRead for FailWriteStream {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl tokio::io::AsyncWrite for FailWriteStream {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        if self.fail_writes.load(Ordering::SeqCst) {
            return std::task::Poll::Ready(Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "injected write failure during close",
            )));
        }
        std::pin::Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        if self.fail_writes.load(Ordering::SeqCst) {
            return std::task::Poll::Ready(Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "injected flush failure during close",
            )));
        }
        std::pin::Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

struct FailWriteTransport {
    inner: Arc<dyn HostTransport>,
    fail_writes: Arc<AtomicBool>,
}

impl HostTransport for FailWriteTransport {
    fn name(&self) -> &'static str {
        "fail-write-test"
    }

    fn connect<'a>(
        &'a self,
        target: &'a deskpane_gpui::transport::TransportTarget,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<
                    Output = Result<
                        deskpane_gpui::transport::ConnectedTransport,
                        deskpane_gpui::transport::TransportError,
                    >,
                > + Send
                + 'a,
        >,
    > {
        let inner = Arc::clone(&self.inner);
        let fail_writes = Arc::clone(&self.fail_writes);
        Box::pin(async move {
            let mut connected = inner.connect(target).await?;
            connected.stream = Box::new(FailWriteStream {
                inner: connected.stream,
                fail_writes,
            });
            Ok(connected)
        })
    }
}

async fn start_stall_proxy(host_port: u16) -> (u16, Arc<AtomicBool>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let stall = Arc::new(AtomicBool::new(false));
    let stall_bg = Arc::clone(&stall);
    tokio::spawn(async move {
        while let Ok((client_stream, _)) = listener.accept().await {
            let stall_conn = Arc::clone(&stall_bg);
            tokio::spawn(async move {
                let Ok(host_stream) = TcpStream::connect(("127.0.0.1", host_port)).await else {
                    return;
                };
                let (mut cr, mut cw) = client_stream.into_split();
                let (mut hr, mut hw) = host_stream.into_split();
                let stall_c2h = Arc::clone(&stall_conn);
                let c2h = tokio::spawn(async move {
                    use tokio::io::{AsyncReadExt, AsyncWriteExt};
                    let mut buf = [0u8; 4096];
                    loop {
                        let Ok(n) = cr.read(&mut buf).await else {
                            break;
                        };
                        if n == 0 {
                            break;
                        }
                        if stall_c2h.load(Ordering::SeqCst) {
                            // Hold the socket open without forwarding to Host so
                            // the close confirmation deadline expires.
                            std::future::pending::<()>().await;
                        }
                        if hw.write_all(&buf[..n]).await.is_err() {
                            break;
                        }
                    }
                });
                let stall_h2c = Arc::clone(&stall_conn);
                let h2c = tokio::spawn(async move {
                    use tokio::io::{AsyncReadExt, AsyncWriteExt};
                    let mut buf = [0u8; 4096];
                    loop {
                        let Ok(n) = hr.read(&mut buf).await else {
                            break;
                        };
                        if n == 0 {
                            break;
                        }
                        if stall_h2c.load(Ordering::SeqCst) {
                            std::future::pending::<()>().await;
                        }
                        if cw.write_all(&buf[..n]).await.is_err() {
                            break;
                        }
                    }
                });
                let _ = tokio::join!(c2h, h2c);
            });
        }
    });
    (port, stall)
}

#[tokio::test]
async fn terminal_close_reports_unconfirmed_on_disconnect_and_timeout_on_stall() {
    if host_running_elevated_windows() {
        return;
    }

    let host = HostFixture::new();
    let server = host.listen().await;
    let host_port = server.local_addr.port();

    // 1. Disconnect case: cut proxy before closing -> must report `close_unconfirmed`,
    //    never `closed: true`.
    let (cut_port, cut_tx) = start_cut_proxy(host_port).await;
    let dir1 = tempfile::tempdir().unwrap();
    let store1 = ClientStoreData {
        client_id: "mac".into(),
        client_name: "Mac".into(),
        hosts: vec![host.record("host-disc", cut_port, "mac")],
    };
    let mcp1 = isolated_service(
        &dir1,
        &store1,
        Some(host.transport()),
        Arc::new(UnavailableRemoteAppProvider),
    );
    enable_mcp(&mcp1);
    mcp1.register_agent("disc-agent", "Disconnect Agent").unwrap();
    mcp1.grant("disc-agent", "host-disc", McpAction::TerminalOpen, GrantScope::Host)
        .unwrap();

    let opened1 = mcp1
        .dispatcher
        .call_tool(
            Some("disc-agent"),
            "terminal_open",
            json!({ "host_id": "host-disc" }),
        )
        .await;
    assert!(!is_tool_error(&opened1), "open failed: {opened1}");
    let sid1 = opened1["structuredContent"]["session"]["sessionId"]
        .as_str()
        .unwrap()
        .to_string();
    mcp1.grant(
        "disc-agent",
        "host-disc",
        McpAction::TerminalClose,
        GrantScope::Session {
            session_id: sid1.clone(),
        },
    )
    .unwrap();

    // Cut the network link and wait for the client mirror to leave Online.
    let _ = cut_tx.send(1);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let sessions = mcp1.sessions.list_all_terminal_sessions_for_ui();
        if sessions
            .iter()
            .find(|s| s.session_id == sid1)
            .is_some_and(|s| s.status != "online")
        {
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "session did not detect disconnect");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let close_disc = mcp1
        .dispatcher
        .call_tool(
            Some("disc-agent"),
            "terminal_close",
            json!({ "host_id": "host-disc", "session_id": sid1 }),
        )
        .await;
    assert!(
        is_tool_error(&close_disc),
        "disconnected close must not report success: {close_disc}"
    );
    assert_eq!(reason_code(&close_disc), "close_unconfirmed");
    mcp1.shutdown();

    // 2. Timeout case: blackhole proxy keeps TCP open after close -> the client
    //    hits CLOSE_TIMEOUT -> must report `terminal_timeout`, never `closed: true`.
    let (stall_port, stall_flag) = start_stall_proxy(host_port).await;
    let dir2 = tempfile::tempdir().unwrap();
    let store2 = ClientStoreData {
        client_id: "mac".into(),
        client_name: "Mac".into(),
        hosts: vec![host.record("host-stall", stall_port, "mac")],
    };
    let mcp2 = isolated_service(
        &dir2,
        &store2,
        Some(host.transport()),
        Arc::new(UnavailableRemoteAppProvider),
    );
    enable_mcp(&mcp2);
    mcp2.register_agent("stall-agent", "Stall Agent").unwrap();
    mcp2.grant("stall-agent", "host-stall", McpAction::TerminalOpen, GrantScope::Host)
        .unwrap();

    let opened2 = mcp2
        .dispatcher
        .call_tool(
            Some("stall-agent"),
            "terminal_open",
            json!({ "host_id": "host-stall" }),
        )
        .await;
    assert!(!is_tool_error(&opened2), "open failed: {opened2}");
    let sid2 = opened2["structuredContent"]["session"]["sessionId"]
        .as_str()
        .unwrap()
        .to_string();
    mcp2.grant(
        "stall-agent",
        "host-stall",
        McpAction::TerminalClose,
        GrantScope::Session {
            session_id: sid2.clone(),
        },
    )
    .unwrap();

    // Freeze forwarding so TerminalClose is never confirmed by the Host.
    stall_flag.store(true, Ordering::SeqCst);
    let close_timeout = mcp2
        .dispatcher
        .call_tool(
            Some("stall-agent"),
            "terminal_close",
            json!({ "host_id": "host-stall", "session_id": sid2 }),
        )
        .await;
    assert!(
        is_tool_error(&close_timeout),
        "timed-out close must not report success: {close_timeout}"
    );
    assert_eq!(reason_code(&close_timeout), "terminal_timeout");
    mcp2.shutdown();

    // 3. Write BrokenPipe case: inject BrokenPipe right when TerminalClose is
    //    written -> must report `close_unconfirmed`, never `closed: true`.
    let fail_writes = Arc::new(AtomicBool::new(false));
    let fail_transport: Arc<dyn HostTransport> = Arc::new(FailWriteTransport {
        inner: host.transport(),
        fail_writes: Arc::clone(&fail_writes),
    });
    let dir3 = tempfile::tempdir().unwrap();
    let store3 = ClientStoreData {
        client_id: "mac".into(),
        client_name: "Mac".into(),
        hosts: vec![host.record("host-broken", host_port, "mac")],
    };
    let mcp3 = isolated_service(
        &dir3,
        &store3,
        Some(fail_transport),
        Arc::new(UnavailableRemoteAppProvider),
    );
    enable_mcp(&mcp3);
    mcp3.register_agent("broken-agent", "Broken Agent").unwrap();
    mcp3.grant(
        "broken-agent",
        "host-broken",
        McpAction::TerminalOpen,
        GrantScope::Host,
    )
    .unwrap();
    let opened3 = mcp3
        .dispatcher
        .call_tool(
            Some("broken-agent"),
            "terminal_open",
            json!({ "host_id": "host-broken" }),
        )
        .await;
    assert!(!is_tool_error(&opened3), "open failed: {opened3}");
    let sid3 = opened3["structuredContent"]["session"]["sessionId"]
        .as_str()
        .unwrap()
        .to_string();
    mcp3.grant(
        "broken-agent",
        "host-broken",
        McpAction::TerminalClose,
        GrantScope::Session {
            session_id: sid3.clone(),
        },
    )
    .unwrap();

    fail_writes.store(true, Ordering::SeqCst);
    let close_broken = mcp3
        .dispatcher
        .call_tool(
            Some("broken-agent"),
            "terminal_close",
            json!({ "host_id": "host-broken", "session_id": sid3 }),
        )
        .await;
    assert!(
        is_tool_error(&close_broken),
        "BrokenPipe close must not report success: {close_broken}"
    );
    assert_eq!(reason_code(&close_broken), "close_unconfirmed");
    mcp3.shutdown();
}

#[cfg(unix)]
#[tokio::test]
async fn rapid_mcp_restart_keeps_new_unix_socket_reachable() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::UnixStream;

    let dir = tempfile::tempdir().unwrap();
    let store = ClientStoreData {
        client_id: "mac".into(),
        client_name: "Mac".into(),
        hosts: vec![],
    };
    let mcp = isolated_service(&dir, &store, None, Arc::new(UnavailableRemoteAppProvider));
    mcp.register_agent("restart-agent", "Restart Agent").unwrap();

    for _ in 0..8 {
        mcp.set_enabled(true).unwrap();
        mcp.set_enabled(false).unwrap();
    }
    mcp.set_enabled(true).unwrap();
    // Give any previously stopped accept tasks time to wind down and confirm
    // none of them unlinked the active listener's socket file.
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert!(
        mcp.socket_path().exists(),
        "new listener socket must not be deleted by prior listener teardown"
    );

    let stream = UnixStream::connect(mcp.socket_path()).await.unwrap();
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);
    write_half
        .write_all(b"{\"deskpaneMcpAgent\":\"restart-agent\"}\n{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\",\"params\":{}}\n")
        .await
        .unwrap();
    write_half.flush().await.unwrap();
    let mut line = String::new();
    timeout(Duration::from_secs(2), reader.read_line(&mut line))
        .await
        .unwrap()
        .unwrap();
    let resp: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(resp["id"], json!(1));
    assert_eq!(resp["result"], json!({}));
    mcp.shutdown();
}

#[tokio::test]
async fn out_of_order_resize_acknowledgements_do_not_overwrite_newer_dimensions() {
    let dir = tempfile::tempdir().unwrap();
    let store = ClientStoreData {
        client_id: "mac".into(),
        client_name: "Mac".into(),
        hosts: vec![PairedHostRecord {
            host_id: "host-ooo".into(),
            host_name: "OooHost".into(),
            address: "127.0.0.1".into(),
            port: 39450,
            cert_fingerprint: "fp-ooo".into(),
            auth_token: "tok-ooo".into(),
            clipboard_enabled: false,
            selected_display_id: None,
            client_id: None,
            wake_interfaces: Vec::new(),
            power_capable: None,
        }],
    };
    let mcp = isolated_service(&dir, &store, None, Arc::new(UnavailableRemoteAppProvider));
    enable_mcp(&mcp);
    mcp.register_agent("ooo-agent", "OOO Agent").unwrap();

    let sink = Arc::new(QueuedUserTabSink::default());
    let mirror = Arc::new(TerminalMirror::new(
        "tab:host-ooo:1:1".into(),
        "host-ooo".into(),
        TerminalOwner::UserTab,
        80,
        24,
    ));
    sink.attach_mirror(Arc::clone(&mirror));
    mirror.set_status(TerminalSessionStatus::Online, 1, Some("o1".into()), None, None);
    mcp.sessions.register_user_terminal_with_mirror(
        mcp.sessions.pairing_for(&store.hosts[0], &store.client_id).unwrap(),
        Arc::clone(&mirror),
        sink.clone(),
    );
    mcp.grant(
        "ooo-agent",
        "host-ooo",
        McpAction::TerminalWrite,
        GrantScope::Session {
            session_id: "tab:host-ooo:1:1".into(),
        },
    )
    .unwrap();

    let mcp_a = Arc::clone(&mcp);
    let task_a = tokio::spawn(async move {
        mcp_a
            .dispatcher
            .call_tool(
                Some("ooo-agent"),
                "terminal_write",
                json!({
                    "host_id": "host-ooo",
                    "session_id": "tab:host-ooo:1:1",
                    "resize": { "cols": 30, "rows": 10 }
                }),
            )
            .await
    });
    timeout(Duration::from_secs(2), async {
        while sink.queued_resizes.lock().len() < 1 {
            sink.queue_notify.notified().await;
        }
    })
    .await
    .unwrap();

    let mcp_b = Arc::clone(&mcp);
    let task_b = tokio::spawn(async move {
        mcp_b
            .dispatcher
            .call_tool(
                Some("ooo-agent"),
                "terminal_write",
                json!({
                    "host_id": "host-ooo",
                    "session_id": "tab:host-ooo:1:1",
                    "resize": { "cols": 55, "rows": 22 }
                }),
            )
            .await
    });
    timeout(Duration::from_secs(2), async {
        while sink.queued_resizes.lock().len() < 2 {
            sink.queue_notify.notified().await;
        }
    })
    .await
    .unwrap();

    // Apply A then B in serialized sink order, but deliver B's reply BEFORE A's
    // so task_a finishes after task_b. Mirror must stay at (55, 22).
    let mut queued = std::mem::take(&mut *sink.queued_resizes.lock());
    let (cols_b, rows_b, _, reply_b) = queued.pop().unwrap();
    let (cols_a, rows_a, _, reply_a) = queued.pop().unwrap();
    mirror.set_size(cols_a, rows_a);
    mirror.set_size(cols_b, rows_b);
    let _ = reply_b.unwrap().send(Ok(()));
    let res_b = timeout(Duration::from_secs(2), task_b).await.unwrap().unwrap();
    assert!(!is_tool_error(&res_b));
    let _ = reply_a.unwrap().send(Ok(()));
    let res_a = timeout(Duration::from_secs(2), task_a).await.unwrap().unwrap();
    assert!(!is_tool_error(&res_a));

    let snap = mirror.snapshot(None);
    assert_eq!((snap.cols, snap.rows), (55, 22));
    mcp.shutdown();
}

#[tokio::test]
async fn register_agent_rolls_back_in_memory_state_when_save_fails() {
    let dir = tempfile::tempdir().unwrap();
    let store = ClientStoreData {
        client_id: "mac".into(),
        client_name: "Mac".into(),
        hosts: vec![],
    };
    let mcp = isolated_service(&dir, &store, None, Arc::new(UnavailableRemoteAppProvider));
    mcp.register_agent("agent-rb", "Original Label").unwrap();

    // Block policy persistence by replacing the file path with a directory.
    let policy_path = dir.path().join("mcp_policy.json");
    let _ = std::fs::remove_file(&policy_path);
    std::fs::create_dir(&policy_path).unwrap();

    // Updating an existing agent must roll back its label on save error.
    assert!(mcp.register_agent("agent-rb", "Mutated Label").is_err());
    let agents = mcp.policy.snapshot().agents;
    assert_eq!(agents.len(), 1);
    assert_eq!(agents[0].agent_id, "agent-rb");
    assert_eq!(agents[0].label, "Original Label");

    // Registering a brand-new agent must roll back the insertion on save error.
    assert!(mcp.register_agent("agent-ghost", "Ghost").is_err());
    let agents = mcp.policy.snapshot().agents;
    assert_eq!(agents.len(), 1);
    assert!(!agents.iter().any(|a| a.agent_id == "agent-ghost"));

    mcp.shutdown();
}

mod close_confirmation {
    use super::*;
    use deskpane_gpui::model::state::TransportKind;
    use deskpane_gpui::transport::{ConnectedTransport, TransportError, TransportTarget};
    use deskpane_protocol::{
        ErrorCode, ErrorMessage, MessageBody, TerminalExit, TerminalOutput, TerminalWelcome,
        Welcome, WireMessage, encode_frame, encode_terminal_bytes, read_message, write_message,
    };
    use tokio::io::{AsyncWriteExt, DuplexStream};

    struct OneStream(Mutex<Option<DuplexStream>>);

    impl HostTransport for OneStream {
        fn name(&self) -> &'static str {
            "scripted-terminal"
        }

        fn connect<'a>(
            &'a self,
            _: &'a TransportTarget,
        ) -> deskpane_gpui::transport::BoxFuture<'a, Result<ConnectedTransport, TransportError>>
        {
            Box::pin(async move {
                Ok(ConnectedTransport {
                    stream: Box::new(self.0.lock().take().unwrap()),
                    transport_kind: TransportKind::Lan,
                    peer_fingerprint: "test".into(),
                    endpoint: None,
                    iroh_connection: None,
                })
            })
        }
    }

    #[derive(Debug, Clone, Copy)]
    enum Reply {
        Exit,
        FragmentedOutputThenExit,
        SlowOutputThenExit,
        BareEof,
        ErrorThenEof,
        TruncatedHeader,
        WrongSession,
    }

    fn scripted_store() -> ClientStoreData {
        ClientStoreData {
            client_id: "mac".into(),
            client_name: "Mac".into(),
            hosts: vec![PairedHostRecord {
                host_id: "host".into(),
                host_name: "Host".into(),
                address: "127.0.0.1".into(),
                port: 0,
                cert_fingerprint: "test".into(),
                auth_token: "test".into(),
                clipboard_enabled: false,
                selected_display_id: None,
                client_id: None,
                wake_interfaces: Vec::new(),
                power_capable: None,
            }],
        }
    }

    #[tokio::test]
    async fn replacement_pairing_never_inherits_desktop_or_user_tabs() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = scripted_store();
        let mut other = store.hosts[0].clone();
        other.host_id = "other".into();
        other.client_id = Some("fixed".into());
        store.hosts.push(other);
        let service = restart(&dir, &store);
        service.policy.set_enabled(true).unwrap();
        service.register_agent("test", "Test").unwrap();
        let grant_lists = |host| {
            for action in [McpAction::QueryDevices, McpAction::QuerySessions] {
                service
                    .grant("test", host, action, GrantScope::Host)
                    .unwrap();
            }
        };
        grant_lists("host");
        grant_lists("other");
        let original = store.hosts[0].clone();
        let pairing = service
            .sessions
            .pairing_for(&original, &store.client_id)
            .unwrap();
        let unaffected = service
            .sessions
            .pairing_for(&store.hosts[1], &store.client_id)
            .unwrap();
        let desktop = DesktopSessionSnapshot {
            pairing_generation: pairing,
            host_id: "host".into(),
            control_state: ControlState::ViewOnly,
        };
        service.set_desktop_session(Some(desktop.clone()));
        let tab = |id: &str, host: &str| {
            Arc::new(TerminalMirror::new(
                id.into(),
                host.into(),
                TerminalOwner::UserTab,
                80,
                24,
            ))
        };
        let old = tab("old-tab", "host");
        let old_sink = Arc::new(RecordingUserTabSink::default());
        let other_sink = Arc::new(RecordingUserTabSink::default());
        service
            .sessions
            .register_user_terminal_with_mirror(pairing, old.clone(), old_sink.clone());
        service.sessions.register_user_terminal_with_mirror(
            unaffected,
            tab("other-tab", "other"),
            other_sink.clone(),
        );
        let list = |args| {
            service
                .dispatcher
                .call_tool(Some("test"), "list_sessions", args)
        };

        // Freezing the inherited ID explicitly and changing the route keep the
        // existing desktop and user tab available under their original grants.
        store.hosts[0].client_id = Some(store.client_id.clone());
        store.hosts[0].port = 42;
        service.sync_paired_hosts(&store);
        let kept = list(json!({"host_id":"host"})).await;
        assert_eq!(
            kept["structuredContent"]["sessions"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
        assert_eq!(
            service
                .sessions
                .pairing_for(&store.hosts[0], &store.client_id),
            Some(pairing)
        );

        store.hosts[0].client_id = Some("replacement".into());
        service.sync_paired_hosts(&store);
        grant_lists("host");
        assert!(
            service
                .sessions
                .pairing_for(&original, &store.client_id)
                .is_none()
        );
        // The original workspace and desktop may continue publishing updates.
        // Neither can register against the new identity, even on shell rotation.
        service.set_desktop_session(Some(desktop.clone()));
        service
            .sessions
            .register_user_terminal_with_mirror(pairing, old.clone(), old_sink.clone());
        service
            .sessions
            .replace_user_terminal(&old, tab("late-tab", "host"), old_sink.clone());
        let filtered = list(json!({"host_id":"host"})).await;
        assert_eq!(filtered["structuredContent"]["sessions"], json!([]));
        let all = list(json!({})).await;
        let sessions = all["structuredContent"]["sessions"].as_array().unwrap();
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0]["sessionId"], "other-tab");
        let ui = service.sessions.list_all_terminal_sessions_for_ui();
        assert_eq!(ui.len(), 1);
        assert_eq!(ui[0].session_id, "other-tab");
        let devices = query(&service).await;
        let devices = &devices["structuredContent"]["devices"];
        assert_eq!(devices[0]["hostId"], "host");
        assert_eq!(devices[0]["desktopSessionOpen"], false);
        assert_eq!(devices[0]["terminalSessionCount"], 0);
        assert_eq!(devices[1]["terminalSessionCount"], 1);

        // A new dial can report the replacement desktop. A delayed report
        // from the old dial must neither overwrite nor clear the new one.
        let fresh = service
            .sessions
            .pairing_for(&store.hosts[0], &store.client_id)
            .unwrap();
        service.set_desktop_session(Some(DesktopSessionSnapshot {
            pairing_generation: fresh,
            host_id: "host".into(),
            control_state: ControlState::Paused,
        }));
        service.set_desktop_session(Some(desktop));
        let current = list(json!({"host_id":"host"})).await;
        assert_eq!(
            current["structuredContent"]["sessions"][0]["status"],
            "paused"
        );
        assert!(!old_sink.closed.load(Ordering::SeqCst));
        assert!(!other_sink.closed.load(Ordering::SeqCst));
        service.shutdown();
    }

    fn restart(dir: &tempfile::TempDir, store: &ClientStoreData) -> Arc<McpService> {
        isolated_service(dir, store, None, Arc::new(UnavailableRemoteAppProvider))
    }

    fn save_query_grant(dir: &tempfile::TempDir, store: &ClientStoreData) {
        let service = restart(dir, store);
        service.policy.set_enabled(true).unwrap();
        service.register_agent("test", "Test").unwrap();
        service
            .grant("test", "host", McpAction::QueryDevices, GrantScope::Host)
            .unwrap();
        service.shutdown();
    }

    async fn query(service: &McpService) -> Value {
        service
            .dispatcher
            .call_tool(Some("test"), "list_devices", json!({}))
            .await
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn policy_update_handoff() {
        use deskpane_gpui::mcp::policy::PolicyUnavailable;
        use deskpane_gpui::update::install::READY;
        use std::{fs, process::Command, time::Instant};

        const CHILD: &str = "DESKPANE_TEST_MCP_REPLACEMENT";
        let store = scripted_store();
        if let Some(path) = std::env::var_os(CHILD) {
            let root = std::path::Path::new(&path);
            let replacement = isolated_service_at(root, &store, None, Arc::new(UnavailableRemoteAppProvider));
            replacement.retry_policy_handoff();
            assert_eq!(replacement.policy.snapshot().unavailable, Some(PolicyUnavailable::Waiting));
            assert!(!replacement.is_listening());
            assert!(replacement.set_enabled(true).is_err());
            assert!(replacement.register_agent("early", "Early").is_err());
            assert!(is_tool_error(&query(&replacement).await));
            if root.join("rollback").exists() {
                replacement.shutdown();
                return;
            }

            // Model the first frame without invoking update cleanup or launching the app.
            fs::write(root.join("ready"), b"").unwrap();
            let start = Instant::now();
            while replacement.policy.snapshot().unavailable == Some(PolicyUnavailable::Waiting) {
                assert!(start.elapsed() < READY);
                sleep(Duration::from_millis(10)).await;
                replacement.retry_policy_handoff();
            }
            assert!(replacement.is_listening());
            assert!(!is_tool_error(&query(&replacement).await));
            let live = replacement.policy.snapshot();
            let persisted = McpPolicyStore::new(root.join("mcp_policy.json")).load().unwrap();
            assert!(live.enabled && persisted.enabled);
            assert_eq!(live.grants, persisted.grants);
            assert_eq!(live.agents, persisted.agents);
            assert_eq!(live.agents[0].label, "Final");
            replacement.revoke_grant(&live.grants[0].grant_id).unwrap();
            replacement.shutdown();
            return;
        }

        for rollback in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path();
            let owner = restart(&dir, &store);
            owner.set_enabled(true).unwrap();
            owner.register_agent("test", "Test").unwrap();
            owner.grant("test", "host", McpAction::QueryDevices, GrantScope::Host).unwrap();
            let path = root.join("mcp_policy.json");
            let before = fs::read(&path).unwrap();
            if rollback {
                fs::write(root.join("rollback"), b"").unwrap();
            }
            let start = Instant::now();
            let mut child = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "close_confirmation::policy_update_handoff"])
                .env(CHILD, root)
                .spawn().unwrap();
            while !root.join("ready").exists() {
                if let Some(status) = child.try_wait().unwrap() {
                    assert!(rollback && status.success());
                    break;
                }
                if start.elapsed() >= READY {
                    let _ = child.kill();
                    let _ = child.wait();
                    panic!("replacement missed the readiness deadline");
                }
                sleep(Duration::from_millis(10)).await;
            }
            assert!(start.elapsed() < READY);
            assert_eq!(root.join("ready").exists(), !rollback);
            assert_eq!(fs::read(&path).unwrap(), before);
            assert!(owner.socket_path().exists());
            assert!(!is_tool_error(&query(&owner).await));
            owner.register_agent("test", "Final").unwrap();
            owner.shutdown();
            assert!(child.wait().unwrap().success());
            assert!(owner.set_enabled(true).is_err());
            owner.shutdown();

            let checkpoint = McpPolicyStore::new(path.clone()).load().unwrap();
            let next = restart(&dir, &store);
            let live = next.policy.snapshot();
            assert!(live.enabled && checkpoint.enabled);
            assert_eq!(live.agents[0].label, "Final");
            assert_eq!(live.agents, checkpoint.agents);
            assert_eq!(live.grants, checkpoint.grants);
            assert_eq!(live.grants.len(), usize::from(rollback));
            assert_eq!(is_tool_error(&query(&next).await), !rollback);
            let running = McpPolicyStore::new(path).load().unwrap();
            assert_eq!(running.grants, live.grants);
            assert_eq!(running.enabled, live.enabled);
            next.shutdown();
        }
    }

    #[test]
    fn policy_load_errors_preserve_original() {
        use deskpane_gpui::mcp::policy::PolicyUnavailable;
        use std::fs;

        let dir = tempfile::tempdir().unwrap();
        let store = scripted_store();
        let path = dir.path().join("mcp_policy.json");
        let missing = restart(&dir, &store);
        assert_eq!(missing.policy.snapshot().unavailable, None);
        missing.shutdown();
        assert!(!path.exists());

        for reason in [PolicyUnavailable::Invalid, PolicyUnavailable::Read] {
            let original = br#"{"enabled":true,"cleanShutdown":true,"grants":["#;
            let sentinel = if reason == PolicyUnavailable::Read {
                fs::create_dir(&path).unwrap();
                path.join("original")
            } else {
                path.clone()
            };
            fs::write(&sentinel, original).unwrap();
            let service = restart(&dir, &store);
            service.retry_policy_handoff();
            assert_eq!(service.policy.snapshot().unavailable, Some(reason));
            assert!(!service.policy.is_enabled());
            assert!(service.set_enabled(true).is_err());
            assert!(!service.is_listening());
            assert!(service.register_agent("test", "Test").is_err());
            assert!(service.policy.emergency_stop_all().is_err());
            service.shutdown();
            assert_eq!(fs::read(&sentinel).unwrap(), original);
            fs::remove_file(sentinel).unwrap();
        }
    }

    #[tokio::test]
    async fn restart_requires_a_matching_effective_pairing_before_dispatch() {
        for explicit in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let mut store = scripted_store();
            store.hosts[0].auth_token = "private-token".into();
            store.hosts[0].cert_fingerprint = "private-fingerprint".into();
            if explicit {
                store.hosts[0].client_id = Some("explicit".into());
            }
            save_query_grant(&dir, &store);
            let raw = std::fs::read_to_string(dir.path().join("mcp_policy.json")).unwrap();
            assert!(!raw.contains("private-token") && !raw.contains("private-fingerprint"));
            store.hosts[0].host_name = "Renamed".into();
            store.hosts[0].port = 42;
            if explicit {
                store.client_id = "new-installation".into();
            } else {
                store.hosts[0].client_id = Some(store.client_id.clone());
            }
            let same = restart(&dir, &store);
            assert_eq!(
                query(&same).await["structuredContent"]["devices"][0]["hostName"],
                "Renamed"
            );
            same.shutdown();
            drop(same);

            if explicit {
                store.hosts[0].client_id = Some("replacement".into());
            } else {
                store.hosts[0].client_id = None;
                store.client_id = "replacement".into();
            }
            let changed = restart(&dir, &store);
            assert!(changed.policy.snapshot().grants.is_empty());
            assert_eq!(reason_code(&query(&changed).await), "permission_denied");
            changed.shutdown();
        }
    }

    #[tokio::test]
    async fn missing_pairing_or_legacy_unbound_grant_cannot_survive_restart() {
        for missing_host in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let mut store = scripted_store();
            save_query_grant(&dir, &store);
            if missing_host {
                store.hosts.clear();
            } else {
                let path = dir.path().join("mcp_policy.json");
                let mut policy: Value =
                    serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
                assert!(
                    policy["grants"][0]
                        .as_object_mut()
                        .unwrap()
                        .remove("pairingBinding")
                        .is_some()
                );
                std::fs::write(path, serde_json::to_vec(&policy).unwrap()).unwrap();
            }
            let service = restart(&dir, &store);
            assert!(service.policy.snapshot().grants.is_empty());
            assert_eq!(reason_code(&query(&service).await), "permission_denied");
            service.shutdown();
        }
    }

    #[tokio::test]
    async fn failed_revocation_cannot_restore_a_stale_file_on_restart() {
        for pairing_change in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let store = scripted_store();
            save_query_grant(&dir, &store);
            let service = restart(&dir, &store);
            assert!(!is_tool_error(&query(&service).await));
            let path = dir.path().join("mcp_policy.json");
            let stale = dir.path().join("stale.json");
            // Keep the exact last successful write, including the grant.
            std::fs::rename(&path, &stale).unwrap();
            std::fs::create_dir(&path).unwrap();
            if pairing_change {
                let mut changed = store.clone();
                changed.client_id = "changed".into();
                service.sync_paired_hosts(&changed);
                assert!(
                    service
                        .audit
                        .recent(8)
                        .iter()
                        .any(|event| event.reason_code == "persistence_failed")
                );
            } else {
                let grant = &service.policy.snapshot().grants[0];
                assert!(service.revoke_grant(&grant.grant_id).is_err());
            }
            assert!(service.status_snapshot().policy.persistence_failed);
            assert_eq!(reason_code(&query(&service).await), "permission_denied");
            service.shutdown();
            drop(service);
            std::fs::remove_dir(&path).unwrap();
            std::fs::rename(stale, &path).unwrap();
            let reopened = restart(&dir, &store);
            assert!(!reopened.policy.is_enabled());
            assert!(reopened.policy.snapshot().grants.is_empty());
            reopened.policy.set_enabled(true).unwrap();
            assert_eq!(reason_code(&query(&reopened).await), "permission_denied");
            reopened.shutdown();
        }
    }

    async fn open_scripted() -> (tempfile::TempDir, Arc<McpService>, DuplexStream, String) {
        open_paired(&scripted_store()).await
    }

    async fn open_paired(
        store: &ClientStoreData,
    ) -> (tempfile::TempDir, Arc<McpService>, DuplexStream, String) {
        let dir = tempfile::tempdir().unwrap();
        // A one-byte pipe makes writing the prefix a deterministic barrier:
        // the reader must have consumed the header before we ask to close.
        let (client, mut host) = tokio::io::duplex(1);
        let service = isolated_service(
            &dir,
            store,
            Some(Arc::new(OneStream(Mutex::new(Some(client))))),
            Arc::new(UnavailableRemoteAppProvider),
        );
        enable_mcp(&service);
        service.register_agent("test", "Test").unwrap();
        service
            .grant("test", "host", McpAction::TerminalOpen, GrantScope::Host)
            .unwrap();
        let open =
            service
                .dispatcher
                .call_tool(Some("test"), "terminal_open", json!({"host_id": "host"}));
        let welcome = WireMessage::v1(MessageBody::Welcome(Welcome {
            session_id: "remote".into(),
            host_id: "host".into(),
            host_name: "Host".into(),
            capabilities: Default::default(),
            heartbeat_interval_ms: 2000,
            heartbeat_timeout_ms: 8000,
            control_enabled: false,
            clipboard_enabled: false,
            selected_display: None,
            displays: vec![],
            route_ticket: None,
            file_transfer: None,
            app_catalog: None,
            remote_app: None,
            physical_interfaces: None,
            terminal: Some(TerminalWelcome {
                session_id: "remote".into(),
                resumed: false,
                cols: 80,
                rows: 24,
                retention_ms: 5000,
                buffer_start_seq: 1,
                next_output_seq: 1,
            }),
        }));
        let (opened, ()) = tokio::join!(open, async {
            let MessageBody::Hello(hello) = read_message(&mut host).await.unwrap().unwrap().body
            else {
                panic!("expected terminal hello");
            };
            assert!(matches!(
                hello.session,
                Some(deskpane_protocol::SessionRequest::Terminal { .. })
            ));
            assert!(hello.capabilities.terminal);
            assert!(!hello.capabilities.remote_apps && !hello.capabilities.remote_app_audio);
            assert_eq!(
                hello.client_id,
                store.hosts[0].client_id(store.client_id.clone())
            );
            write_message(&mut host, &welcome).await.unwrap();
        });
        assert!(!is_tool_error(&opened), "{opened}");
        let sid = opened["structuredContent"]["session"]["sessionId"]
            .as_str()
            .unwrap();
        (dir, service, host, sid.to_string())
    }

    async fn check_pairing_change(explicit: bool) {
        let mut store = scripted_store();
        if explicit {
            store.hosts[0].client_id = Some("paired-client".into());
        }
        let (_dir, service, mut host, sid) = open_paired(&store).await;
        let scope = GrantScope::Session {
            session_id: sid.clone(),
        };
        service
            .grant("test", "host", McpAction::TerminalRead, scope)
            .unwrap();
        let grants = service.policy.snapshot().grants;
        assert_eq!(grants.len(), 2);
        let args = json!({"host_id":"host","session_id":sid,"after_seq":0,"wait_ms":10000});
        let read = service
            .dispatcher
            .call_tool(Some("test"), "terminal_read", args.clone());
        tokio::pin!(read);
        tokio::select! {
            biased;
            result = &mut read => panic!("read did not wait: {result}"),
            () = std::future::ready(()) => {}
        }

        // A new route, a rename and equivalent ways of spelling the same
        // client ID must preserve the open shell, both grants and its read.
        store.hosts[0].host_name = "Renamed".into();
        store.hosts[0].port = 42;
        if explicit {
            store.client_id = "different-installation".into();
        } else {
            store.hosts[0].client_id = Some(store.client_id.clone());
        }
        service.sync_paired_hosts(&store);
        if !explicit {
            store.hosts[0].client_id = None;
            service.sync_paired_hosts(&store);
        }
        assert_eq!(service.policy.snapshot().grants, grants);
        let live = service.sessions.list_all_terminal_sessions_for_ui();
        assert_eq!(live.len(), 1);
        assert_eq!(live[0].session_id, sid);
        assert_eq!(live[0].status, "online");
        tokio::select! {
            biased;
            result = &mut read => panic!("equivalent pairing interrupted the read: {result}"),
            () = std::future::ready(()) => {}
        }

        // Keep Host ID, certificate and token unchanged in both cases.
        if explicit {
            store.hosts[0].client_id = Some("replacement-client".into());
        } else {
            store.client_id = "replacement-installation".into();
        }
        service.sync_paired_hosts(&store);
        assert!(service.policy.snapshot().grants.is_empty());
        assert!(
            service
                .sessions
                .list_all_terminal_sessions_for_ui()
                .is_empty()
        );
        let result = read.await;
        assert!(is_tool_error(&result), "{result}");
        assert_eq!(reason_code(&result), "host_unpaired");
        assert!(result["structuredContent"].get("recentOutput").is_none());
        let late = service
            .dispatcher
            .call_tool(Some("test"), "terminal_read", args)
            .await;
        assert_eq!(reason_code(&late), "permission_denied");
        while !matches!(
            read_message(&mut host).await.unwrap().unwrap().body,
            MessageBody::TerminalClose(_)
        ) {}
        service.shutdown();
    }

    #[tokio::test]
    async fn explicit_client_identity_controls_grants_pending_read_and_shell() {
        timeout(WAIT, check_pairing_change(true)).await.unwrap();
    }

    #[tokio::test]
    async fn inherited_tls_identity_controls_grants_pending_read_and_shell() {
        timeout(WAIT, check_pairing_change(false)).await.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn ipc_read_cancellation_while_waiting_and_after_delivery_starts() {
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
        use tokio::net::UnixStream;

        timeout(WAIT, async {
            let (_dir, service, mut host, sid) = open_scripted().await;
            service
                .grant(
                    "test",
                    "host",
                    McpAction::TerminalRead,
                    GrantScope::Session {
                        session_id: sid.clone(),
                    },
                )
                .unwrap();
            let socket = UnixStream::connect(service.socket_path()).await.unwrap();
            let (rx, mut tx) = socket.into_split();
            let mut rx = BufReader::new(rx);
            tx.write_all(b"{\"deskpaneMcpAgent\":\"test\"}\n")
                .await
                .unwrap();
            for id in [1, 2] {
                let request = json!({
                    "jsonrpc": "2.0", "method": "tools/call", "id": id,
                    "params": {"name": "terminal_read", "arguments": {
                        "host_id": "host", "session_id": sid, "after_seq": 0, "wait_ms": 10000
                    }}
                });
                tx.write_all(format!("{request}\n").as_bytes())
                    .await
                    .unwrap();
                while !service
                    .activity
                    .snapshot()
                    .active_operations
                    .iter()
                    .any(|op| {
                        op.action == McpAction::TerminalRead && op.request_id == Some(json!(id))
                    })
                {
                    tokio::task::yield_now().await;
                }
                let mut line = String::new();
                if id == 2 {
                    let output = WireMessage::v1(MessageBody::TerminalOutput(TerminalOutput {
                        session_id: "remote".into(),
                        seq: 1,
                        data: encode_terminal_bytes(b"delivered\r\n"),
                        replay: false,
                        truncated: false,
                    }));
                    write_message(&mut host, &output).await.unwrap();
                    // Wait for the first response byte on the real socket.
                    // This does not assume when the server queued the line.
                    assert_eq!(rx.read_u8().await.unwrap(), b'{');
                    line.push('{');
                }
                let cancel = json!({
                    "jsonrpc": "2.0", "method": "notifications/cancelled",
                    "params": {"requestId": id}
                });
                tx.write_all(format!("{cancel}\n").as_bytes())
                    .await
                    .unwrap();
                rx.read_line(&mut line).await.unwrap();
                let response: Value = serde_json::from_str(&line).unwrap();
                assert_eq!(response["id"], id);
                let result = &response["result"];
                if id == 1 {
                    assert!(is_tool_error(result));
                    assert_eq!(reason_code(result), "client_cancelled");
                    assert!(result["structuredContent"].get("recentOutput").is_none());
                } else {
                    assert!(!is_tool_error(result));
                    assert_eq!(result["structuredContent"]["recentOutput"], "delivered\r\n");
                }
            }
            // The server processes cancellation synchronously before ping.
            tx.write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"ping\",\"id\":3}\n")
                .await
                .unwrap();
            let mut line = String::new();
            rx.read_line(&mut line).await.unwrap();
            assert_eq!(serde_json::from_str::<Value>(&line).unwrap()["id"], 3);
            service.shutdown();
        })
        .await
        .unwrap();
    }

    async fn close_with(reply: Reply) -> Value {
        let (_dir, service, mut host, sid) = open_scripted().await;
        service
            .grant(
                "test",
                "host",
                McpAction::TerminalClose,
                GrantScope::Session {
                    session_id: sid.clone(),
                },
            )
            .unwrap();
        let output = encode_frame(&WireMessage::v1(MessageBody::TerminalOutput(
            TerminalOutput {
                session_id: "remote".into(),
                seq: 1,
                data: encode_terminal_bytes(b"partial"),
                replay: false,
                truncated: false,
            },
        )))
        .unwrap();
        if matches!(reply, Reply::FragmentedOutputThenExit) {
            host.write_all(&output[..9]).await.unwrap();
        }
        let close = service.dispatcher.call_tool(
            Some("test"),
            "terminal_close",
            json!({"host_id": "host", "session_id": sid}),
        );
        let (result, ()) = tokio::join!(close, async move {
            while !matches!(
                read_message(&mut host).await.unwrap().unwrap().body,
                MessageBody::TerminalClose(_)
            ) {}
            match reply {
                Reply::BareEof => return,
                Reply::TruncatedHeader => {
                    host.write_all(&[0, 0]).await.unwrap();
                    return;
                }
                Reply::ErrorThenEof => {
                    let error = WireMessage::v1(MessageBody::Error(ErrorMessage {
                        code: ErrorCode::TerminalClosed,
                        message: "replaced".into(),
                        fatal: true,
                    }));
                    write_message(&mut host, &error).await.unwrap();
                    return;
                }
                Reply::FragmentedOutputThenExit => host.write_all(&output[9..]).await.unwrap(),
                Reply::SlowOutputThenExit => {
                    // The Host may still be draining the PTY after two seconds.
                    sleep(Duration::from_millis(2200)).await;
                    host.write_all(&output).await.unwrap();
                }
                Reply::Exit | Reply::WrongSession => {}
            }
            let session = if matches!(reply, Reply::WrongSession) {
                "other"
            } else {
                "remote"
            };
            let exit = WireMessage::v1(MessageBody::TerminalExit(TerminalExit {
                session_id: session.into(),
                reason: "exited".into(),
                exit_code: Some(0),
            }));
            write_message(&mut host, &exit).await.unwrap();
        });
        service.shutdown();
        result
    }

    #[derive(Debug, Clone, Copy)]
    enum BeforeReadResumes {
        Nothing,
        Revoke,
        RevokeAndRegrant,
        StopAll,
        Cancel,
        Unpair,
    }

    #[derive(Debug, Clone, Copy)]
    enum ResumeAt {
        FinalOutput,
        DriverCleanup,
    }

    async fn pending_final_read(timing: ResumeAt, action: BeforeReadResumes) -> Value {
        use deskpane_gpui::mcp::protocol::RequestContext;
        let (_dir, service, mut host, sid) = open_scripted().await;
        let grant = service
            .grant(
                "test",
                "host",
                McpAction::TerminalRead,
                GrantScope::Session {
                    session_id: sid.clone(),
                },
            )
            .unwrap();
        let output = |seq, data: &[u8]| {
            WireMessage::v1(MessageBody::TerminalOutput(TerminalOutput {
                session_id: "remote".into(),
                seq,
                data: encode_terminal_bytes(data),
                replay: false,
                truncated: false,
            }))
        };
        write_message(&mut host, &output(1, b"earlier\n\xe4\xb8"))
            .await
            .unwrap();
        while service.sessions.list_all_terminal_sessions_for_ui()[0].output_seq != Some(1) {
            tokio::task::yield_now().await;
        }
        let args = json!({"host_id":"host","session_id":sid,"after_seq":1,"wait_ms":10000});
        let pending = service.dispatcher.call_tool_with_context(
            Some("test"),
            "terminal_read",
            args.clone(),
            RequestContext::new(None, Some(json!(42)), None),
        );
        tokio::pin!(pending);
        // Poll exactly once, without spawning. Neither the final frame nor
        // the exit can resume this call until we explicitly poll it again.
        tokio::select! {
            biased;
            result = &mut pending => panic!("read returned before final output: {result}"),
            () = std::future::ready(()) => {}
        }
        let mut tail = encode_frame(&output(2, b"\xad final-marker\r\n")).unwrap();
        let exit = WireMessage::v1(MessageBody::TerminalExit(TerminalExit {
            session_id: "remote".into(),
            exit_code: Some(17),
            reason: "exited".into(),
        }));
        let wait_for_cleanup = async || {
            while !service
                .sessions
                .list_all_terminal_sessions_for_ui()
                .is_empty()
                || service.policy.has_any_session_grant("host", &sid)
            {
                tokio::task::yield_now().await;
            }
            // No new read can see a completed shell, even with the same identity.
            let late = service
                .dispatcher
                .call_tool(Some("test"), "terminal_read", args.clone())
                .await;
            assert!(is_tool_error(&late));
            assert_eq!(reason_code(&late), "permission_denied");
        };
        match timing {
            ResumeAt::FinalOutput => {
                // Hold back Exit until the caller has received the result.
                // Cancel after output wakes the read but before its next poll.
                host.write_all(&tail).await.unwrap();
                while service.sessions.list_all_terminal_sessions_for_ui()[0].output_seq != Some(2) {
                    tokio::task::yield_now().await;
                }
            }
            ResumeAt::DriverCleanup => {
                tail.extend(encode_frame(&exit).unwrap());
                host.write_all(&tail).await.unwrap();
                wait_for_cleanup().await;
            }
        }
        match action {
            BeforeReadResumes::Nothing => {}
            BeforeReadResumes::Revoke => {
                assert!(service.revoke_grant(&grant.grant_id).unwrap().is_some());
            }
            BeforeReadResumes::RevokeAndRegrant => {
                // Exercise the lease independently of activity cancellation.
                assert!(service.policy.revoke_grant(&grant.grant_id).unwrap().is_some());
                service
                    .grant("test", "host", McpAction::TerminalRead, grant.scope)
                    .unwrap();
            }
            BeforeReadResumes::StopAll => {
                service.emergency_stop_all().unwrap();
            }
            BeforeReadResumes::Cancel => {
                assert_eq!(
                    service.activity.cancel_request(
                        None,
                        &json!(42),
                        CancelReason::ClientCancelled
                    ),
                    1
                );
            }
            BeforeReadResumes::Unpair => {
                service.sync_paired_hosts(&ClientStoreData {
                    client_id: "mac".into(),
                    client_name: "Mac".into(),
                    hosts: vec![],
                });
            }
        }
        let result = pending.await;
        if matches!(timing, ResumeAt::FinalOutput) {
            assert_eq!(
                service.activity.cancel_request(None, &json!(42), CancelReason::ClientCancelled),
                0,
                "completed read must be retired"
            );
            write_message(&mut host, &exit).await.unwrap();
            wait_for_cleanup().await;
        }
        service.shutdown();
        result
    }

    #[tokio::test]
    async fn pending_read_woken_by_final_output_respects_cancellation_before_exit() {
        let read = |action| timeout(WAIT, pending_final_read(ResumeAt::FinalOutput, action));
        let result = read(BeforeReadResumes::Nothing).await.unwrap();
        assert!(!is_tool_error(&result), "{result}");
        let snapshot = &result["structuredContent"];
        assert_eq!(snapshot["recentOutput"], "\u{4e2d} final-marker\r\n");
        assert_eq!(snapshot["outputSeq"], 2);
        assert_eq!(snapshot["status"], "online");
        assert!(snapshot["exitCode"].is_null());

        let cancelled = read(BeforeReadResumes::Cancel).await.unwrap();
        assert!(is_tool_error(&cancelled), "{cancelled}");
        assert_eq!(reason_code(&cancelled), "client_cancelled");
        assert!(!cancelled.to_string().contains("final-marker"));
        assert!(cancelled["structuredContent"].get("recentOutput").is_none());
    }

    #[tokio::test]
    async fn pending_read_receives_final_utf8_and_exit_code_after_driver_cleanup() {
        let result = timeout(
            WAIT,
            pending_final_read(ResumeAt::DriverCleanup, BeforeReadResumes::Nothing),
        )
        .await
        .unwrap();
        assert!(!is_tool_error(&result), "{result}");
        let snapshot = &result["structuredContent"];
        assert_eq!(snapshot["recentOutput"], "\u{4e2d} final-marker\r\n");
        assert_eq!(snapshot["status"], "exited");
        assert_eq!(snapshot["exitCode"], 17);
        assert_eq!(snapshot["outputSeq"], 2);
    }

    #[tokio::test]
    async fn revoked_or_cancelled_read_cannot_obtain_final_snapshot_after_cleanup() {
        for (action, reason) in [
            (BeforeReadResumes::Revoke, "revoked_in_flight"),
            (BeforeReadResumes::RevokeAndRegrant, "revoked_in_flight"),
            (BeforeReadResumes::StopAll, "emergency_stopped"),
            (BeforeReadResumes::Cancel, "client_cancelled"),
            (BeforeReadResumes::Unpair, "host_unpaired"),
        ] {
            let result = timeout(WAIT, pending_final_read(ResumeAt::DriverCleanup, action))
                .await
                .unwrap();
            assert!(is_tool_error(&result), "{action:?}: {result}");
            assert_eq!(reason_code(&result), reason, "{action:?}: {result}");
            assert!(!result.to_string().contains("final-marker"));
            assert!(result["structuredContent"].get("recentOutput").is_none());
        }
    }

    #[tokio::test]
    async fn close_allows_the_host_to_drain_slow_final_output() {
        let result = timeout(WAIT, close_with(Reply::SlowOutputThenExit))
            .await
            .unwrap();
        assert_eq!(result["structuredContent"]["closed"], true, "{result}");
    }

    #[tokio::test]
    async fn only_the_attached_shell_exit_confirms_close() {
        for reply in [Reply::Exit, Reply::FragmentedOutputThenExit] {
            let result = timeout(WAIT, close_with(reply)).await.unwrap();
            assert_eq!(
                result["structuredContent"]["closed"], true,
                "{reply:?}: {result}"
            );
        }
        for reply in [
            Reply::BareEof,
            Reply::TruncatedHeader,
            Reply::ErrorThenEof,
            Reply::WrongSession,
        ] {
            let result = timeout(WAIT, close_with(reply)).await.unwrap();
            assert!(is_tool_error(&result), "{reply:?}: {result}");
            assert_eq!(
                reason_code(&result),
                "close_unconfirmed",
                "{reply:?}: {result}"
            );
        }
    }
}

#[test]
fn terminal_recent_output_completes_utf8_once_across_incremental_reads() {
    // One byte per frame covers every split of two Chinese characters and
    // a four-byte emoji, including frames that complete no text at all.
    let source = "start \u{4e2d}\u{6587} \u{1f680} end";
    for owner in [TerminalOwner::UserTab, TerminalOwner::Mcp] {
        let mirror = TerminalMirror::new("tab".into(), "test".into(), owner, 80, 24);
        let mut seen = String::new();
        let mut after = 0;
        for (index, byte) in source.bytes().enumerate() {
            let seq = index as u64 + 1;
            mirror.record_output(seq, &[byte], false, String::new(), 80, 24);
            // A replay of the same sequence must leave a partial scalar intact.
            mirror.record_output(seq, b"duplicate", false, String::new(), 80, 24);
            let next = mirror.snapshot(Some(after));
            assert_eq!(next.output_seq, seq);
            assert!(!next.truncated);
            seen.push_str(&next.recent_output);
            assert!(source.starts_with(&seen), "{seen:?}");
            after = next.output_seq;
            assert!(mirror.snapshot(Some(after)).recent_output.is_empty());
        }
        assert_eq!(seen, source);
        assert_eq!(mirror.snapshot(None).recent_output, source);
    }
}

#[test]
fn terminal_utf8_suffix_is_bound_to_one_contiguous_shell_stream() {
    for owner in [TerminalOwner::UserTab, TerminalOwner::Mcp] {
        let new = |id: &str| TerminalMirror::new(id.into(), "test".into(), owner, 80, 24);
        let put = |mirror: &TerminalMirror, seq, bytes: &[u8], truncated| {
            mirror.record_output(seq, bytes, truncated, String::new(), 80, 24);
        };
        let first = new("first");
        first.set_status(
            TerminalSessionStatus::Online,
            1,
            Some("shell".into()),
            None,
            None,
        );
        put(&first, 1, b"before \xe4\xb8", false);
        assert_eq!(first.snapshot(None).recent_output, "before ");
        first.set_status(TerminalSessionStatus::Reconnecting, 1, None, None, None);
        first.set_status(
            TerminalSessionStatus::Online,
            2,
            Some("shell".into()),
            None,
            None,
        );
        put(&first, 2, b"\xad \xf0\x9f", false);
        assert_eq!(first.snapshot(Some(1)).recent_output, "\u{4e2d} ");

        // A different shell cannot consume the first shell's pending bytes.
        let second = new("second");
        put(&second, 1, b"\x9a\x80 fresh", false);
        assert_eq!(
            second.snapshot(None).recent_output,
            "\u{fffd}\u{fffd} fresh"
        );
        put(&first, 3, b"\x9a\x80!", false);
        assert_eq!(first.snapshot(Some(2)).recent_output, "\u{1f680}!");
        first.mark_closed();

        for (seq, truncated) in [(3, false), (2, true)] {
            let mirror = new("gap");
            put(&mirror, 1, b"lost \xe4\xb8", false);
            put(&mirror, seq, b"\xad next \xff tail", truncated);
            let snapshot = mirror.snapshot(None);
            assert!(snapshot.truncated);
            assert_eq!(snapshot.recent_output, "\u{fffd} next \u{fffd} tail");
        }
    }
}
