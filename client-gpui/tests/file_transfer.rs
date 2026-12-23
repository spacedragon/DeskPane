use std::fs;
use std::sync::Arc;
use std::time::Duration;

use deskpane_gpui::model::store::PairedHostRecord;
use deskpane_gpui::transport::{
    FileTransferClientEvent, FileTransferCommand, FileTransferConnection, TlsTcpTransport,
};
use deskpane_host::config::{HostStore, PairedClient};
use deskpane_host::desktop::mock::MockDesktopBackend;
use deskpane_host::file_transfer::pacer::VideoQueuePressure;
use deskpane_host::server::start_tls_server;
use deskpane_host::session::HostRuntime;
use deskpane_protocol::{ConflictDecision, ConflictPolicy, ErrorCode};
use tempfile::TempDir;

struct LoopbackHost {
    addr: std::net::SocketAddr,
    fingerprint: String,
    runtime: Arc<HostRuntime>,
    root_dir: TempDir,
    _state_dir: TempDir,
    server: deskpane_host::server::RunningHostServer,
}

impl LoopbackHost {
    async fn start() -> Self {
        let state_dir = tempfile::tempdir().unwrap();
        let root_dir = tempfile::tempdir().unwrap();
        let store = HostStore::new(state_dir.path()).unwrap();
        let mut state = store.load_state().unwrap();
        let identity = store.load_or_generate_tls("TestHost").unwrap();
        let fingerprint = identity.fingerprint_sha256.clone();

        state.paired_clients = [("mac", true), ("denied", false)]
            .map(|(id, file_transfer_enabled)| PairedClient {
                client_id: id.into(),
                client_name: id.into(),
                auth_token: format!("{id}-token"),
                clipboard_enabled: true,
                gamepad_enabled: false,
                gamepad_revision: 0,
                terminal_enabled: false,
                file_transfer_enabled,
                paired_at_unix: 1,
            })
            .into();
        store.save_state(&state).unwrap();

        let desktop = Arc::new(MockDesktopBackend::default());
        let mut runtime = HostRuntime::new(store, state, desktop, false, None);
        runtime.file_transfer_root = Some(root_dir.path().to_path_buf());
        let runtime = Arc::new(runtime);
        let server = start_tls_server("127.0.0.1:0", &identity, runtime.clone())
            .await
            .unwrap();
        let addr = server.local_addr;
        Self {
            addr,
            fingerprint,
            runtime,
            root_dir,
            _state_dir: state_dir,
            server,
        }
    }

    fn record(&self, client_id: &str) -> PairedHostRecord {
        PairedHostRecord {
            host_id: "host-1".into(),
            host_name: "TestHost".into(),
            address: self.addr.ip().to_string(),
            port: self.addr.port(),
            cert_fingerprint: self.fingerprint.clone(),
            auth_token: format!("{client_id}-token"),
            clipboard_enabled: true,
            selected_display_id: None,
        }
    }
}

#[tokio::test]
async fn client_file_transfer_connection_e2e_upload_download_conflict_and_permissions() {
    let host = LoopbackHost::start().await;
    let transport = Arc::new(TlsTcpTransport);
    let pressure = VideoQueuePressure::new();

    // 1. Unauthorized client gets PermissionDenied without retry loop.
    let (denied_conn, denied_rx) = FileTransferConnection::new(
        host.record("denied"),
        "denied".into(),
        "DeniedMac".into(),
        transport.clone(),
        pressure.clone(),
    );
    denied_conn.connect(None);
    loop {
        let ev = tokio::time::timeout(Duration::from_secs(5), denied_rx.recv())
            .await
            .unwrap()
            .unwrap();
        if let FileTransferClientEvent::Disconnected {
            code, retryable, ..
        } = ev.event
        {
            assert_eq!(code, Some(ErrorCode::FileTransferPermissionDenied));
            assert!(!retryable);
            break;
        }
    }
    denied_conn.close();

    // 2. Authorized client connects without entering desktop, uploads Chinese file,
    //    hits ConflictRequired on second upload, resolves KeepBoth, and downloads back!
    let (conn, rx) = FileTransferConnection::new(
        host.record("mac"),
        "mac".into(),
        "Mac".into(),
        transport,
        pressure,
    );
    conn.connect(None);

    let default_dir = loop {
        let ev = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .unwrap()
            .unwrap();
        if let FileTransferClientEvent::Ready(w) = ev.event {
            break w.default_dir;
        }
    };

    let src_dir = tempfile::tempdir().unwrap();
    let src_file = src_dir.path().join("中文测试.txt");
    fs::write(&src_file, "你好 DeskPane 文件传输!".as_bytes()).unwrap();

    // First upload
    assert!(conn.send(FileTransferCommand::Upload {
        transfer_id: "u1".into(),
        local_sources: vec![src_file.clone()],
        remote_dest_dir: default_dir.clone(),
        conflict_policy: ConflictPolicy::Ask,
        resume_token: Some("u1".into()),
    }));
    loop {
        let ev = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .unwrap()
            .unwrap();
        if let FileTransferClientEvent::TransferCompleted {
            transfer_id,
            success,
            ..
        } = ev.event
        {
            if transfer_id == "u1" {
                assert!(success);
                break;
            }
        }
    }
    assert_eq!(
        fs::read_to_string(host.root_dir.path().join("中文测试.txt")).unwrap(),
        "你好 DeskPane 文件传输!"
    );

    // Second upload of same name with ConflictPolicy::Ask -> must trigger ConflictRequired & never overwrite!
    fs::write(&src_file, "第二份内容".as_bytes()).unwrap();
    assert!(conn.send(FileTransferCommand::Upload {
        transfer_id: "u2".into(),
        local_sources: vec![src_file.clone()],
        remote_dest_dir: default_dir.clone(),
        conflict_policy: ConflictPolicy::Ask,
        resume_token: Some("u2".into()),
    }));
    let mut saw_conflict = false;
    loop {
        let ev = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .unwrap()
            .unwrap();
        match ev.event {
            FileTransferClientEvent::ConflictRequired {
                transfer_id,
                entry_id,
                relative_path,
            } if transfer_id == "u2" => {
                saw_conflict = true;
                assert_eq!(relative_path, "中文测试.txt");
                conn.send(FileTransferCommand::ResolveConflict {
                    transfer_id,
                    entry_id,
                    decision: ConflictDecision::KeepBoth,
                    apply_to_all: false,
                });
            }
            FileTransferClientEvent::TransferCompleted {
                transfer_id,
                success,
                ..
            } if transfer_id == "u2" => {
                assert!(success);
                break;
            }
            _ => {}
        }
    }
    assert!(saw_conflict);
    assert_eq!(
        fs::read_to_string(host.root_dir.path().join("中文测试.txt")).unwrap(),
        "你好 DeskPane 文件传输!"
    );
    assert_eq!(
        fs::read_to_string(host.root_dir.path().join("中文测试 (1).txt")).unwrap(),
        "第二份内容"
    );

    // Download the renamed file back to a local folder.
    let dl_dir = tempfile::tempdir().unwrap();
    let remote_path = host
        .root_dir
        .path()
        .join("中文测试 (1).txt")
        .to_string_lossy()
        .into_owned();
    assert!(conn.send(FileTransferCommand::Download {
        transfer_id: "d1".into(),
        remote_source_path: remote_path,
        local_dest_dir: dl_dir.path().to_path_buf(),
        conflict_policy: ConflictPolicy::Ask,
        resume_token: Some("d1".into()),
    }));
    loop {
        let ev = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .unwrap()
            .unwrap();
        if let FileTransferClientEvent::TransferCompleted {
            transfer_id,
            success,
            saved_paths,
            ..
        } = ev.event
        {
            if transfer_id == "d1" {
                assert!(success);
                assert_eq!(saved_paths.len(), 1);
                break;
            }
        }
    }
    assert_eq!(
        fs::read_to_string(dl_dir.path().join("中文测试 (1).txt")).unwrap(),
        "第二份内容"
    );

    conn.close();
    drop(host.runtime);
    host.server.shutdown().await;
}
