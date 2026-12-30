//! End-to-end positive and negative tests for DeskPane's local MCP service.
//!
//! Uses isolated temporary directories and an in-process local `HostRuntime`
//! with real TLS + PTY terminals so no personal profile or session is touched.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use deskpane_gpui::mcp::McpService;
use deskpane_gpui::mcp::audit::{AuditLogger, AuditOutcome};
use deskpane_gpui::mcp::policy::{GrantScope, McpAction, McpPolicyEngine, McpPolicyStore};
use deskpane_gpui::mcp::protocol::JsonRpcRequest;
use deskpane_gpui::mcp::remote_app::{
    BoxFuture, RemoteAppCatalog, RemoteAppDescriptor, RemoteAppError, RemoteAppProvider,
    RemoteAppSessionInfo, UnavailableRemoteAppProvider, WindowCaptureFrame,
    RemoteWindowDescriptor, WindowKeyEvent, WindowMouseEvent,
};
use deskpane_gpui::mcp::sessions::{
    SessionRegistry, TerminalMirror, TerminalOwner, TerminalSessionStatus, TerminalSink,
};
use deskpane_gpui::model::store::{ClientStoreData, PairedHostRecord};
use deskpane_gpui::transport::{DeskPaneTransport, HostTransport, InputRejected, IrohTransport};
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
        let runtime = Arc::new(HostRuntime::new(store, state, desktop, false, None));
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
    let policy = Arc::new(McpPolicyEngine::open(McpPolicyStore::new(
        dir.path().join("mcp_policy.json"),
    )));
    let audit = Arc::new(AuditLogger::open(dir.path().join("mcp_audit.jsonl")));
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
        dir.path().join("mcp.sock"),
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
    mcp.sessions
        .register_user_terminal_with_mirror(Arc::clone(&user_mirror), user_sink.clone());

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
