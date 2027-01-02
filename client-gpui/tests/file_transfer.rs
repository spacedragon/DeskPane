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
                kind: Default::default(),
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
        let mut runtime = HostRuntime::new(store, state, desktop, None);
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
            client_id: None,
            wake_interfaces: Vec::new(),
            power_capable: None,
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

#[tokio::test]
async fn first_download_counts_only_received_bytes() {
    download_progress(false, false).await;
}

#[tokio::test]
async fn verified_download_resume_counts_the_prefix_once() {
    download_progress(true, false).await;
}

#[tokio::test]
async fn changed_download_prefix_restarts_at_zero_without_double_counting() {
    download_progress(true, true).await;
}

async fn download_progress(checkpoint: bool, change_source: bool) {
    use deskpane_host::file_transfer::transfer::{StreamingEntryReader, TransferReceiver};
    use deskpane_protocol::{FILE_TRANSFER_MAX_CHUNK_BYTES, FileTransferManifestEntry};

    let host = LoopbackHost::start().await;
    let local = tempfile::tempdir().unwrap();
    let name = "download.bin";
    let source = host.root_dir.path().join(name);
    let chunk = FILE_TRANSFER_MAX_CHUNK_BYTES;
    let mut bytes = vec![42; 3 * chunk + 17];
    fs::write(&source, &bytes).unwrap();

    // Persist exactly one chunk with the real receiver, without timing a network cut.
    if checkpoint {
        let entry = FileTransferManifestEntry {
            entry_id: 1,
            relative_path: name.into(),
            is_dir: false,
            size_bytes: bytes.len() as u64,
            modified_unix_ms: None,
            sha256: None,
        };
        let (mut receiver, _) = TransferReceiver::prepare(
            "first".into(),
            local.path(),
            ConflictPolicy::Ask,
            Some("stable".into()),
            vec![entry],
        )
        .unwrap();
        let mut reader = StreamingEntryReader::open(&source, 0, None).unwrap();
        let (part, _) = reader.next_chunk("first", 1, chunk).unwrap().unwrap();
        assert_eq!(receiver.apply_chunk(&part).acked_offset, chunk as u64);
    }
    if change_source {
        bytes[0] ^= 1;
        fs::write(&source, &bytes).unwrap();
    }

    let (conn, rx) = FileTransferConnection::new(
        host.record("mac"),
        "mac".into(),
        "Mac".into(),
        Arc::new(TlsTcpTransport),
        VideoQueuePressure::new(),
    );
    conn.connect(None);
    while !matches!(
        next_transfer_event(&rx).await,
        FileTransferClientEvent::Ready(_)
    ) {}
    assert!(conn.send(FileTransferCommand::Download {
        transfer_id: "download".into(),
        remote_source_path: source.to_string_lossy().into_owned(),
        local_dest_dir: local.path().into(),
        conflict_policy: ConflictPolicy::Ask,
        resume_token: Some("stable".into()),
    }));

    let resume = checkpoint && !change_source;
    let mut expected = if resume { chunk } else { 0 };
    loop {
        match next_transfer_event(&rx).await {
            FileTransferClientEvent::TransferStarted { .. } => {}
            FileTransferClientEvent::TransferProgress {
                bytes_transferred,
                total_bytes,
                resumed,
                ..
            } => {
                expected = (expected + chunk).min(bytes.len());
                assert_eq!(bytes_transferred, expected as u64);
                assert_eq!(total_bytes, bytes.len() as u64);
                assert_eq!(resumed, resume);
            }
            FileTransferClientEvent::TransferCompleted {
                success,
                total_bytes,
                ..
            } => {
                assert!(success);
                assert_eq!(expected, bytes.len());
                assert_eq!(total_bytes, bytes.len() as u64);
                break;
            }
            other => panic!("unexpected event {other:?}"),
        }
    }
    assert!(fs::read(local.path().join(name)).unwrap() == bytes);
    assert_eq!(fs::read_dir(local.path()).unwrap().count(), 1);
    conn.close();
    host.server.shutdown().await;
}

async fn next_transfer_event(
    rx: &async_channel::Receiver<deskpane_gpui::transport::FileTransferEvent>,
) -> FileTransferClientEvent {
    let event = tokio::time::timeout(Duration::from_secs(15), rx.recv())
        .await
        .expect("transfer stalled")
        .unwrap()
        .event;
    assert!(
        !matches!(event, FileTransferClientEvent::Disconnected { .. }),
        "{event:?}"
    );
    event
}

#[tokio::test]
async fn failed_transfers_release_slots_and_leave_other_work_alive() {
    use FileTransferClientEvent::*;
    use deskpane_host::file_transfer::path_safety::part_file_paths;
    let host = LoopbackHost::start().await;
    let root = host.root_dir.path();
    let local = tempfile::tempdir().unwrap();
    let (conn, rx) = FileTransferConnection::new(
        host.record("mac"),
        "mac".into(),
        "Mac".into(),
        Arc::new(TlsTcpTransport),
        VideoQueuePressure::new(),
    );
    conn.connect(None);
    while !matches!(next_transfer_event(&rx).await, Ready(_)) {}
    let upload = |id: &str, name: &str| {
        assert!(conn.send(FileTransferCommand::Upload {
            transfer_id: id.into(),
            local_sources: vec![local.path().join(name)],
            remote_dest_dir: String::new(),
            conflict_policy: ConflictPolicy::Ask,
            resume_token: None,
        }));
    };
    let download = |id: &str, name: &str| {
        assert!(conn.send(FileTransferCommand::Download {
            transfer_id: id.into(),
            remote_source_path: root.join(name).to_string_lossy().into_owned(),
            local_dest_dir: local.path().to_owned(),
            conflict_policy: ConflictPolicy::Ask,
            resume_token: None,
        }));
    };
    let resolve = |id: &str, entry_id| {
        assert!(conn.send(FileTransferCommand::ResolveConflict {
            transfer_id: id.into(),
            entry_id,
            decision: ConflictDecision::Overwrite,
            apply_to_all: false,
        }));
    };

    // Keep an unrelated transfer open across failures and count each completion once.
    fs::write(root.join("held"), b"old").unwrap();
    fs::write(local.path().join("held"), b"new").unwrap();
    upload("held", "held");
    let held = loop {
        match next_transfer_event(&rx).await {
            ConflictRequired { entry_id, .. } => break entry_id,
            TransferCompleted { .. } => panic!("expected pending conflict"),
            _ => {}
        }
    };
    for id in [
        "write",
        "missing",
        "short-up",
        "short-down",
        "large-up",
        "large-down",
    ] {
        let source = if id.ends_with("down") {
            root
        } else {
            local.path()
        }
        .join(id);
        if id.starts_with("large") {
            fs::create_dir(&source).unwrap();
            for n in 0..1000 {
                fs::write(source.join(format!("{n:04}-{}", "x".repeat(64))), []).unwrap();
            }
            if id == "large-down" {
                assert!(conn.send(FileTransferCommand::ListDir {
                    request_id: "listing".into(),
                    path: Some(source.to_string_lossy().into_owned()),
                }));
                match next_transfer_event(&rx).await {
                    DirListing(reply) => {
                        assert!(reply.entries.is_empty());
                        assert!(reply.error.unwrap().contains("too large"));
                    }
                    other => panic!("{other:?}"),
                }
            }
        } else if id.starts_with("short") {
            fs::write(&source, vec![1u8; 4 * 1024 * 1024]).unwrap();
        } else {
            fs::write(&source, b"body").unwrap();
            if id == "write" {
                let (part, _) = part_file_paths(root, id, id);
                fs::create_dir(part).unwrap();
            } else {
                fs::write(root.join(id), b"old").unwrap();
            }
        }
        if id.ends_with("down") {
            download(id, id)
        } else {
            upload(id, id)
        }
        let mut shortened = false;
        loop {
            match next_transfer_event(&rx).await {
                ConflictRequired {
                    transfer_id,
                    entry_id,
                    ..
                } => {
                    assert_eq!(transfer_id, "missing");
                    fs::remove_file(&source).unwrap();
                    resolve(id, entry_id);
                }
                TransferProgress {
                    transfer_id,
                    bytes_transferred,
                    ..
                } if id.starts_with("short") && !shortened => {
                    assert_eq!(transfer_id, id);
                    assert!(bytes_transferred > 0);
                    fs::OpenOptions::new()
                        .write(true)
                        .open(&source)
                        .unwrap()
                        .set_len(0)
                        .unwrap();
                    shortened = true;
                }
                TransferCompleted {
                    transfer_id,
                    success,
                    error_message,
                    ..
                } => {
                    assert_eq!(transfer_id, id, "duplicate or unrelated completion");
                    assert!(!success);
                    let error = error_message.unwrap();
                    let expected = match id {
                        "write" => "staging file",
                        "missing" => "cannot stat",
                        "short-up" | "short-down" => "unexpected EOF",
                        _ => "too large",
                    };
                    assert!(error.contains(expected), "{id}: {error}");
                    break;
                }
                _ => {}
            }
        }
    }
    resolve("held", held);
    fs::write(local.path().join("empty"), []).unwrap();
    upload("after", "empty");
    let mut remaining = std::collections::HashSet::from(["held", "after"]);
    while !remaining.is_empty() {
        if let TransferCompleted {
            transfer_id,
            success,
            error_message,
            ..
        } = next_transfer_event(&rx).await
        {
            assert!(success, "{error_message:?}");
            assert!(remaining.remove(transfer_id.as_str()));
        }
    }
    assert_eq!(fs::read(root.join("held")).unwrap(), b"new");
    assert_eq!(fs::metadata(root.join("empty")).unwrap().len(), 0);
    conn.close();
    host.server.shutdown().await;
}
