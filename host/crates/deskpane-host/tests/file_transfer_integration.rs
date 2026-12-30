use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use deskpane_host::config::{HostStore, PairedClient};
use deskpane_host::desktop::mock::MockDesktopBackend;
use deskpane_host::file_transfer::pacer::{
    FileTrafficPacer, MAX_PACED_CHUNK_BYTES, MIN_PACED_CHUNK_BYTES,
};
use deskpane_host::file_transfer::path_safety::collect_source_manifest;
use deskpane_host::file_transfer::transfer::{
    sha256_bytes, sha256_file_full, StreamingEntryReader, TransferReceiver,
};
use deskpane_host::session::{handle_connection, HostRuntime};
use deskpane_protocol::{
    encode_file_chunk_bytes, read_message, write_message, Capabilities, ClipboardUpdate,
    ConflictDecision, ConflictPolicy, ConflictResolution, ErrorCode, FileClipboardFetch,
    FileClipboardItem, FileClipboardUpdate, FileTransferAccept, FileTransferCancel,
    FileTransferChunk, FileTransferConflictResolve, FileTransferDirection,
    FileTransferListDirRequest, FileTransferManifestEntry, FileTransferMkdirRequest,
    FileTransferStart, Hello, InputEvent, InputEventMessage, KeyCode, MessageBody, Ping,
    SessionRequest, WireMessage, FILE_TRANSFER_MAX_CHUNK_BYTES, FILE_TRANSFER_MAX_ENTRIES,
};
use tempfile::TempDir;
use tokio::io::{duplex, DuplexStream};

struct Fixture {
    runtime: Arc<HostRuntime>,
    desktop: Arc<MockDesktopBackend>,
    root_dir: TempDir,
    _state_dir: TempDir,
}

fn paired_device(
    client_id: &str,
    file_transfer_enabled: bool,
    clipboard_enabled: bool,
) -> PairedClient {
    PairedClient {
        kind: Default::default(),
        client_id: client_id.into(),
        client_name: client_id.into(),
        auth_token: format!("{client_id}-token"),
        clipboard_enabled,
        gamepad_enabled: false,
        gamepad_revision: 0,
        terminal_enabled: false,
        file_transfer_enabled,
        paired_at_unix: 1,
    }
}

fn make_fixture(clients: Vec<PairedClient>) -> Fixture {
    let state_dir = tempfile::tempdir().unwrap();
    let root_dir = tempfile::tempdir().unwrap();
    let store = HostStore::new(state_dir.path()).unwrap();
    let mut state = store.load_state().unwrap();
    state.paired_clients = clients;
    store.save_state(&state).unwrap();

    let desktop = Arc::new(MockDesktopBackend::default());
    let mut runtime = HostRuntime::new(store, state, desktop.clone(), false, None);
    runtime.file_transfer_root = Some(root_dir.path().to_path_buf());
    Fixture {
        runtime: Arc::new(runtime),
        desktop,
        root_dir,
        _state_dir: state_dir,
    }
}

fn spawn_session(runtime: Arc<HostRuntime>) -> DuplexStream {
    let (client, server) = duplex(256 * 1024);
    tokio::spawn(async move {
        handle_connection(server, runtime).await;
    });
    client
}

async fn open_file_transfer(
    runtime: Arc<HostRuntime>,
    client_id: &str,
    advertise_cap: bool,
) -> (DuplexStream, WireMessage) {
    let mut stream = spawn_session(runtime);
    let hello = WireMessage::v1(MessageBody::Hello(Hello {
        client_id: client_id.into(),
        client_name: client_id.into(),
        auth_token: format!("{client_id}-token"),
        capabilities: Capabilities {
            file_transfer: advertise_cap,
            file_clipboard: advertise_cap,
            ..Default::default()
        },
        session: Some(SessionRequest::FileTransfer { root_hint: None }),
    }));
    write_message(&mut stream, &hello).await.unwrap();
    let reply = tokio::time::timeout(Duration::from_secs(3), read_message(&mut stream))
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    (stream, reply)
}

#[tokio::test]
async fn standalone_bidirectional_chinese_paths_dirs_and_sha256_integrity() {
    let fx = make_fixture(vec![paired_device("mac", true, false)]);
    let (mut stream, reply) = open_file_transfer(fx.runtime.clone(), "mac", true).await;
    let MessageBody::Welcome(welcome) = reply.body else {
        panic!("expected Welcome, got {reply:?}");
    };
    let ft_welcome = welcome.file_transfer.expect("file_transfer welcome");
    assert_eq!(
        ft_welcome.max_chunk_bytes as usize,
        FILE_TRANSFER_MAX_CHUNK_BYTES
    );
    assert!(ft_welcome.supports_resume);

    // 1. Create a Chinese folder remotely without opening desktop.
    write_message(
        &mut stream,
        &WireMessage::v1(MessageBody::FileTransferMkdir(FileTransferMkdirRequest {
            request_id: "mk1".into(),
            parent_dir: ft_welcome.default_dir.clone(),
            name: "中文接收目录".into(),
        })),
    )
    .await
    .unwrap();
    let MessageBody::FileTransferMkdirResult(mk) =
        read_message(&mut stream).await.unwrap().unwrap().body
    else {
        panic!("expected mkdir result");
    };
    assert!(mk.error.is_none());
    let remote_dest = mk.created_path.unwrap();

    // 2. Upload a nested local directory with Chinese filenames & empty subdir.
    let local_src = tempfile::tempdir().unwrap();
    let bundle = local_src.path().join("项目资料");
    fs::create_dir_all(bundle.join("子目录/空目录")).unwrap();
    let payload: Vec<u8> = (0..(120 * 1024)).map(|i| ((i * 31) % 256) as u8).collect();
    fs::write(bundle.join("子目录/中文报告 (终版).bin"), &payload).unwrap();

    let collected = collect_source_manifest(&bundle, FILE_TRANSFER_MAX_ENTRIES).unwrap();
    let entries: Vec<FileTransferManifestEntry> =
        collected.iter().map(|(e, _)| e.clone()).collect();
    write_message(
        &mut stream,
        &WireMessage::v1(MessageBody::FileTransferStart(FileTransferStart {
            transfer_id: "up-cn".into(),
            direction: FileTransferDirection::Upload,
            source_path: String::new(),
            dest_dir: remote_dest.clone(),
            conflict_policy: ConflictPolicy::Ask,
            resume_token: Some("up-cn".into()),
            entries,
        })),
    )
    .await
    .unwrap();

    let MessageBody::FileTransferAccept(accept) =
        read_message(&mut stream).await.unwrap().unwrap().body
    else {
        panic!("expected accept");
    };
    assert!(accept.accepted);

    for (entry, path) in &collected {
        if entry.is_dir {
            continue;
        }
        let mut reader = StreamingEntryReader::open(path, 0, None).unwrap();
        while let Some((chunk, _)) = reader
            .next_chunk("up-cn", entry.entry_id, FILE_TRANSFER_MAX_CHUNK_BYTES)
            .unwrap()
        {
            write_message(
                &mut stream,
                &WireMessage::v1(MessageBody::FileTransferChunk(chunk)),
            )
            .await
            .unwrap();
            let MessageBody::FileTransferAck(ack) =
                read_message(&mut stream).await.unwrap().unwrap().body
            else {
                panic!("expected chunk ack");
            };
            assert!(ack.error_code.is_none(), "{ack:?}");
            if ack.completed {
                assert_eq!(ack.verified_sha256, Some(sha256_bytes(&payload)));
            }
        }
    }
    let MessageBody::FileTransferComplete(done) =
        read_message(&mut stream).await.unwrap().unwrap().body
    else {
        panic!("expected complete");
    };
    assert!(done.success);
    assert_eq!(done.transferred_files, 1);

    let uploaded_file = Path::new(&remote_dest).join("项目资料/子目录/中文报告 (终版).bin");
    assert_eq!(fs::read(&uploaded_file).unwrap(), payload);
    assert!(Path::new(&remote_dest)
        .join("项目资料/子目录/空目录")
        .is_dir());

    // 3. List remote directory and verify Chinese entry appears.
    write_message(
        &mut stream,
        &WireMessage::v1(MessageBody::FileTransferListDir(
            FileTransferListDirRequest {
                request_id: "ls1".into(),
                path: Some(remote_dest.clone()),
            },
        )),
    )
    .await
    .unwrap();
    let MessageBody::FileTransferDirListing(listing) =
        read_message(&mut stream).await.unwrap().unwrap().body
    else {
        panic!("expected listing");
    };
    assert!(listing
        .entries
        .iter()
        .any(|e| e.name == "项目资料" && e.is_dir));

    // 4. Download the nested Chinese directory back to a fresh local folder.
    let local_dl = tempfile::tempdir().unwrap();
    write_message(
        &mut stream,
        &WireMessage::v1(MessageBody::FileTransferStart(FileTransferStart {
            transfer_id: "dl-cn".into(),
            direction: FileTransferDirection::Download,
            source_path: Path::new(&remote_dest)
                .join("项目资料")
                .to_string_lossy()
                .into_owned(),
            dest_dir: String::new(),
            conflict_policy: ConflictPolicy::Ask,
            resume_token: Some("dl-cn".into()),
            entries: Vec::new(),
        })),
    )
    .await
    .unwrap();
    let MessageBody::FileTransferManifest(manifest) =
        read_message(&mut stream).await.unwrap().unwrap().body
    else {
        panic!("expected manifest");
    };
    let (mut receiver, plans) = TransferReceiver::prepare(
        "dl-cn".into(),
        local_dl.path(),
        ConflictPolicy::Ask,
        Some("dl-cn".into()),
        manifest.entries,
    )
    .unwrap();
    write_message(
        &mut stream,
        &WireMessage::v1(MessageBody::FileTransferAccept(FileTransferAccept {
            transfer_id: "dl-cn".into(),
            accepted: true,
            resolved_entries: plans,
            error_code: None,
            error_message: None,
        })),
    )
    .await
    .unwrap();

    loop {
        let msg = read_message(&mut stream).await.unwrap().unwrap();
        match msg.body {
            MessageBody::FileTransferChunk(chunk) => {
                let ack = receiver.apply_chunk(&chunk);
                assert!(ack.error_code.is_none(), "{ack:?}");
                write_message(
                    &mut stream,
                    &WireMessage::v1(MessageBody::FileTransferAck(ack)),
                )
                .await
                .unwrap();
            }
            MessageBody::FileTransferComplete(done) => {
                assert!(done.success);
                break;
            }
            other => panic!("unexpected download msg: {other:?}"),
        }
    }
    let dl_file = local_dl.path().join("项目资料/子目录/中文报告 (终版).bin");
    assert_eq!(sha256_file_full(&dl_file).unwrap(), sha256_bytes(&payload));
    assert!(local_dl.path().join("项目资料/子目录/空目录").is_dir());
}

#[tokio::test]
async fn large_file_interrupt_and_resume_with_prefix_verification() {
    let fx = make_fixture(vec![paired_device("mac", true, false)]);
    let local_src = tempfile::tempdir().unwrap();
    let large_path = local_src.path().join("large_1_5mb.bin");
    // 1.5 MiB across >32 bounded 48 KiB chunks.
    let data: Vec<u8> = (0..(1536 * 1024))
        .map(|i| ((i * 17 + 7) % 256) as u8)
        .collect();
    fs::write(&large_path, &data).unwrap();
    let expected_sha = sha256_bytes(&data);

    let entry = FileTransferManifestEntry {
        entry_id: 1,
        relative_path: "large_1_5mb.bin".into(),
        is_dir: false,
        size_bytes: data.len() as u64,
        modified_unix_ms: None,
        sha256: None,
    };

    // Attempt 1: upload 10 chunks (480 KiB), then drop the connection abruptly.
    {
        let (mut stream, reply) = open_file_transfer(fx.runtime.clone(), "mac", true).await;
        let MessageBody::Welcome(w) = reply.body else {
            panic!("welcome");
        };
        let dest = w.file_transfer.unwrap().default_dir;
        write_message(
            &mut stream,
            &WireMessage::v1(MessageBody::FileTransferStart(FileTransferStart {
                transfer_id: "big-1".into(),
                direction: FileTransferDirection::Upload,
                source_path: String::new(),
                dest_dir: dest,
                conflict_policy: ConflictPolicy::Ask,
                resume_token: Some("stable-resume-key".into()),
                entries: vec![entry.clone()],
            })),
        )
        .await
        .unwrap();
        let _ = read_message(&mut stream).await.unwrap().unwrap();
        let mut reader = StreamingEntryReader::open(&large_path, 0, None).unwrap();
        for _ in 0..10 {
            let (chunk, _) = reader
                .next_chunk("big-1", 1, FILE_TRANSFER_MAX_CHUNK_BYTES)
                .unwrap()
                .unwrap();
            write_message(
                &mut stream,
                &WireMessage::v1(MessageBody::FileTransferChunk(chunk)),
            )
            .await
            .unwrap();
            let _ = read_message(&mut stream).await.unwrap().unwrap();
        }
        // Drop stream without cancelling -> `.part` checkpoint preserved!
    }

    // Attempt 2: reconnect with same resume_token -> Host returns Resume at 480 KiB!
    let (mut stream, reply) = open_file_transfer(fx.runtime.clone(), "mac", true).await;
    let MessageBody::Welcome(w) = reply.body else {
        panic!("welcome");
    };
    let dest = w.file_transfer.unwrap().default_dir;
    write_message(
        &mut stream,
        &WireMessage::v1(MessageBody::FileTransferStart(FileTransferStart {
            transfer_id: "big-2".into(),
            direction: FileTransferDirection::Upload,
            source_path: String::new(),
            dest_dir: dest.clone(),
            conflict_policy: ConflictPolicy::Ask,
            resume_token: Some("stable-resume-key".into()),
            entries: vec![entry],
        })),
    )
    .await
    .unwrap();
    let MessageBody::FileTransferAccept(accept) =
        read_message(&mut stream).await.unwrap().unwrap().body
    else {
        panic!("accept");
    };
    assert!(accept.accepted);
    let plan = &accept.resolved_entries[0];
    assert_eq!(plan.action, ConflictResolution::Resume);
    assert_eq!(
        plan.resume_offset,
        (10 * FILE_TRANSFER_MAX_CHUNK_BYTES) as u64
    );
    assert!(plan.resume_prefix_sha256.is_some());

    let mut reader = StreamingEntryReader::open(
        &large_path,
        plan.resume_offset,
        plan.resume_prefix_sha256.as_deref(),
    )
    .unwrap();
    assert_eq!(reader.offset(), plan.resume_offset);
    while let Some((chunk, _)) = reader
        .next_chunk("big-2", 1, FILE_TRANSFER_MAX_CHUNK_BYTES)
        .unwrap()
    {
        write_message(
            &mut stream,
            &WireMessage::v1(MessageBody::FileTransferChunk(chunk)),
        )
        .await
        .unwrap();
        let MessageBody::FileTransferAck(ack) =
            read_message(&mut stream).await.unwrap().unwrap().body
        else {
            panic!("ack");
        };
        assert!(ack.error_code.is_none());
    }
    let MessageBody::FileTransferComplete(done) =
        read_message(&mut stream).await.unwrap().unwrap().body
    else {
        panic!("complete");
    };
    assert!(done.success);
    assert_eq!(
        sha256_file_full(&Path::new(&dest).join("large_1_5mb.bin")).unwrap(),
        expected_sha
    );
}

#[tokio::test]
async fn conflict_never_auto_overwrites_and_rejects_symlinks_and_tampering() {
    let fx = make_fixture(vec![paired_device("mac", true, false)]);
    fs::write(
        fx.root_dir.path().join("important.txt"),
        b"do-not-overwrite",
    )
    .unwrap();

    let (mut stream, reply) = open_file_transfer(fx.runtime.clone(), "mac", true).await;
    let MessageBody::Welcome(w) = reply.body else {
        panic!("welcome");
    };
    let dest = w.file_transfer.unwrap().default_dir;

    // 1. ConflictPolicy::Ask pauses in ConflictPending; original stays intact until resolved.
    write_message(
        &mut stream,
        &WireMessage::v1(MessageBody::FileTransferStart(FileTransferStart {
            transfer_id: "cf-1".into(),
            direction: FileTransferDirection::Upload,
            source_path: String::new(),
            dest_dir: dest.clone(),
            conflict_policy: ConflictPolicy::Ask,
            resume_token: None,
            entries: vec![FileTransferManifestEntry {
                entry_id: 1,
                relative_path: "important.txt".into(),
                is_dir: false,
                size_bytes: 7,
                modified_unix_ms: None,
                sha256: None,
            }],
        })),
    )
    .await
    .unwrap();
    let MessageBody::FileTransferAccept(accept) =
        read_message(&mut stream).await.unwrap().unwrap().body
    else {
        panic!("accept");
    };
    assert_eq!(
        accept.resolved_entries[0].action,
        ConflictResolution::ConflictPending
    );

    // Resolve with KeepBoth -> creates `important (1).txt`.
    write_message(
        &mut stream,
        &WireMessage::v1(MessageBody::FileTransferConflictResolve(
            FileTransferConflictResolve {
                transfer_id: "cf-1".into(),
                entry_id: 1,
                decision: ConflictDecision::KeepBoth,
                apply_to_all: false,
            },
        )),
    )
    .await
    .unwrap();
    let MessageBody::FileTransferAccept(resolved) =
        read_message(&mut stream).await.unwrap().unwrap().body
    else {
        panic!("resolved accept");
    };
    assert_eq!(
        resolved.resolved_entries[0].resolved_relative_path,
        "important (1).txt"
    );

    // Send tampered chunk first -> rejected with FileTransferIntegrityMismatch.
    let bad_chunk = FileTransferChunk {
        transfer_id: "cf-1".into(),
        entry_id: 1,
        offset: 0,
        data_b64: encode_file_chunk_bytes(b"newfile"),
        chunk_sha256: "f".repeat(64),
        eof: true,
        file_sha256: Some(sha256_bytes(b"newfile")),
    };
    write_message(
        &mut stream,
        &WireMessage::v1(MessageBody::FileTransferChunk(bad_chunk)),
    )
    .await
    .unwrap();
    let MessageBody::FileTransferAck(bad_ack) =
        read_message(&mut stream).await.unwrap().unwrap().body
    else {
        panic!("bad ack");
    };
    assert_eq!(
        bad_ack.error_code,
        Some(ErrorCode::FileTransferIntegrityMismatch)
    );

    // Send valid chunk -> succeeds, preserving original file!
    let good_chunk = FileTransferChunk {
        transfer_id: "cf-1".into(),
        entry_id: 1,
        offset: 0,
        data_b64: encode_file_chunk_bytes(b"newfile"),
        chunk_sha256: sha256_bytes(b"newfile"),
        eof: true,
        file_sha256: Some(sha256_bytes(b"newfile")),
    };
    write_message(
        &mut stream,
        &WireMessage::v1(MessageBody::FileTransferChunk(good_chunk)),
    )
    .await
    .unwrap();
    let _ = read_message(&mut stream).await.unwrap().unwrap();
    let MessageBody::FileTransferComplete(done) =
        read_message(&mut stream).await.unwrap().unwrap().body
    else {
        panic!("complete");
    };
    assert!(done.success);
    assert_eq!(
        fs::read(fx.root_dir.path().join("important.txt")).unwrap(),
        b"do-not-overwrite"
    );
    assert_eq!(
        fs::read(fx.root_dir.path().join("important (1).txt")).unwrap(),
        b"newfile"
    );

    // 2. Symlink in destination directory is strictly refused.
    #[cfg(unix)]
    {
        let outside = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(outside.path(), fx.root_dir.path().join("escape_link")).unwrap();
        write_message(
            &mut stream,
            &WireMessage::v1(MessageBody::FileTransferStart(FileTransferStart {
                transfer_id: "sym-1".into(),
                direction: FileTransferDirection::Upload,
                source_path: String::new(),
                dest_dir: dest,
                conflict_policy: ConflictPolicy::KeepBoth,
                resume_token: None,
                entries: vec![FileTransferManifestEntry {
                    entry_id: 1,
                    relative_path: "escape_link/pwn.txt".into(),
                    is_dir: false,
                    size_bytes: 3,
                    modified_unix_ms: None,
                    sha256: None,
                }],
            })),
        )
        .await
        .unwrap();
        let MessageBody::FileTransferAccept(sym_res) =
            read_message(&mut stream).await.unwrap().unwrap().body
        else {
            panic!("sym accept");
        };
        assert!(!sym_res.accepted);
        assert_eq!(sym_res.error_code, Some(ErrorCode::FileTransferPathDenied));
        assert!(!outside.path().join("pwn.txt").exists());
    }
}

#[tokio::test]
async fn permissions_revocation_and_legacy_capability_gating() {
    let fx = make_fixture(vec![
        paired_device("denied", false, false),
        paired_device("allowed", true, false),
    ]);

    // 1. Default/ungranted device is rejected with FileTransferPermissionDenied.
    let (_s, reply) = open_file_transfer(fx.runtime.clone(), "denied", true).await;
    assert!(matches!(
        reply.body,
        MessageBody::Error(ref e) if e.code == ErrorCode::FileTransferPermissionDenied
    ));

    // 2. Legacy client not advertising `file_transfer` capability is rejected cleanly.
    let (_s, reply) = open_file_transfer(fx.runtime.clone(), "allowed", false).await;
    assert!(matches!(
        reply.body,
        MessageBody::Error(ref e) if e.code == ErrorCode::FileTransferUnavailable
    ));

    // 3. Granted device connects, then live permission revocation immediately terminates it.
    let (mut stream, reply) = open_file_transfer(fx.runtime.clone(), "allowed", true).await;
    assert!(matches!(reply.body, MessageBody::Welcome(_)));
    assert_eq!(fx.runtime.file_transfers.active_count(), 1);

    assert!(fx
        .runtime
        .set_file_transfer_enabled("allowed", false)
        .await
        .unwrap());
    let revoked = tokio::time::timeout(Duration::from_secs(2), read_message(&mut stream))
        .await
        .unwrap()
        .unwrap();
    assert!(
        matches!(
            revoked,
            Some(WireMessage {
                body: MessageBody::Error(ref e),
                ..
            }) if e.code == ErrorCode::FileTransferPermissionDenied
        ) || revoked.is_none()
    );
}

#[tokio::test]
async fn revocation_precedes_queued_download_data_after_an_in_flight_frame() {
    use tokio::io::AsyncReadExt;

    let fx = make_fixture(vec![paired_device("mac", true, false)]);
    let source = fx.root_dir.path().join("synthetic.bin");
    fs::write(&source, vec![42; 1024 * 1024]).unwrap();
    // Smaller than one chunk. The writer will be blocked inside the first
    // frame while the remaining window fills the outbound queue.
    let (mut stream, peer) = duplex(1024);
    tokio::spawn(handle_connection(peer, fx.runtime.clone()));
    let hello = Hello {
        client_id: "mac".into(),
        client_name: "test".into(),
        auth_token: "mac-token".into(),
        capabilities: Capabilities { diagnostic_ids: true, file_transfer: true, ..Default::default() },
        session: Some(SessionRequest::FileTransfer { root_hint: None }),
    };
    write_message(&mut stream, &WireMessage::v1(MessageBody::Hello(hello))).await.unwrap();
    assert!(matches!(read_message(&mut stream).await.unwrap().unwrap().body, MessageBody::Welcome(_)));
    let start = FileTransferStart {
        transfer_id: "queued".into(),
        direction: FileTransferDirection::Download,
        source_path: source.to_string_lossy().into_owned(),
        dest_dir: String::new(),
        conflict_policy: ConflictPolicy::Ask,
        resume_token: None,
        entries: vec![],
    };
    write_message(&mut stream, &WireMessage::v1(MessageBody::FileTransferStart(start))).await.unwrap();
    let MessageBody::FileTransferManifest(manifest) = read_message(&mut stream).await.unwrap().unwrap().body
    else { panic!("expected a download manifest") };
    let dest = tempfile::tempdir().unwrap();
    let (_receiver, plans) = TransferReceiver::prepare(
        "queued".into(), dest.path(), ConflictPolicy::Ask, None, manifest.entries,
    ).unwrap();
    let accept = FileTransferAccept {
        transfer_id: "queued".into(),
        accepted: true,
        resolved_entries: plans,
        error_code: None,
        error_message: None,
    };
    write_message(&mut stream, &WireMessage::v1(MessageBody::FileTransferAccept(accept))).await.unwrap();
    let prefix = [stream.read_u8().await.unwrap()];
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(fx.runtime.revoke_client("mac").await.unwrap());
    let mut pending = prefix.as_slice().chain(stream);
    assert!(matches!(read_message(&mut pending).await.unwrap().unwrap().body, MessageBody::FileTransferChunk(_)));
    let next = read_message(&mut pending).await.unwrap().unwrap().body;
    assert!(matches!(next, MessageBody::Error(e)
        if e.code == ErrorCode::Unauthorized && e.message == "deskpane:invalid_token"));
}

#[tokio::test]
async fn cancel_and_disconnect_do_not_affect_desktop_control_or_other_transfers() {
    let fx = make_fixture(vec![paired_device("mac", true, true)]);

    // Open a desktop control session first.
    let mut desktop_stream = spawn_session(fx.runtime.clone());
    write_message(
        &mut desktop_stream,
        &WireMessage::v1(MessageBody::Hello(Hello {
            client_id: "mac".into(),
            client_name: "Mac".into(),
            auth_token: "mac-token".into(),
            capabilities: Capabilities {
                clipboard_text: true,
                file_transfer: true,
                file_clipboard: true,
                ..Default::default()
            },
            session: Some(SessionRequest::Desktop),
        })),
    )
    .await
    .unwrap();
    let MessageBody::Welcome(desk_welcome) = read_message(&mut desktop_stream)
        .await
        .unwrap()
        .unwrap()
        .body
    else {
        panic!("expected desktop welcome");
    };
    assert!(desk_welcome.capabilities.file_clipboard);

    // Open a concurrent independent file transfer session, start a transfer, cancel it, then drop it.
    let (mut ft_stream, ft_reply) = open_file_transfer(fx.runtime.clone(), "mac", true).await;
    let MessageBody::Welcome(ft_w) = ft_reply.body else {
        panic!("ft welcome");
    };
    let dest = ft_w.file_transfer.unwrap().default_dir;

    write_message(
        &mut ft_stream,
        &WireMessage::v1(MessageBody::FileTransferStart(FileTransferStart {
            transfer_id: "cancel-me".into(),
            direction: FileTransferDirection::Upload,
            source_path: String::new(),
            dest_dir: dest,
            conflict_policy: ConflictPolicy::KeepBoth,
            resume_token: None,
            entries: vec![FileTransferManifestEntry {
                entry_id: 1,
                relative_path: "partial.bin".into(),
                is_dir: false,
                size_bytes: 100_000,
                modified_unix_ms: None,
                sha256: None,
            }],
        })),
    )
    .await
    .unwrap();
    let _ = read_message(&mut ft_stream).await.unwrap().unwrap();
    write_message(
        &mut ft_stream,
        &WireMessage::v1(MessageBody::FileTransferCancel(FileTransferCancel {
            transfer_id: "cancel-me".into(),
            reason: "user_cancelled".into(),
        })),
    )
    .await
    .unwrap();
    let MessageBody::FileTransferComplete(cancelled) =
        read_message(&mut ft_stream).await.unwrap().unwrap().body
    else {
        panic!("expected cancel complete");
    };
    assert!(!cancelled.success);
    drop(ft_stream);

    // Desktop control session must still process Ping & InputEvent without interruption!
    write_message(
        &mut desktop_stream,
        &WireMessage::v1(MessageBody::Ping(Ping {
            seq: 42,
            sent_at_ms: 1000,
        })),
    )
    .await
    .unwrap();
    write_message(
        &mut desktop_stream,
        &WireMessage::v1(MessageBody::InputEvent(InputEventMessage::display(
            1,
            InputEvent::Key {
                key: KeyCode::KeyA,
                pressed: true,
                repeat: false,
            },
        ))),
    )
    .await
    .unwrap();
    let pong = tokio::time::timeout(Duration::from_secs(2), read_message(&mut desktop_stream))
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(matches!(pong.body, MessageBody::Pong(p) if p.seq == 42));
}

async fn legacy_reply(stream: &mut DuplexStream) -> MessageBody {
    tokio::time::timeout(Duration::from_secs(3), read_message(stream))
        .await
        .expect("legacy desktop reply timed out")
        .unwrap()
        .unwrap()
        .body
}

async fn legacy_desktop_offer(
    fx: &Fixture,
) -> (
    DuplexStream,
    deskpane_protocol::Welcome,
    deskpane_protocol::FileClipboardAck,
) {
    let mut stream = spawn_session(fx.runtime.clone());
    let hello = Hello {
        client_id: "mac".into(),
        client_name: "Mac".into(),
        auth_token: "mac-token".into(),
        capabilities: Capabilities {
            file_transfer: true,
            file_clipboard: true,
            ..Default::default()
        },
        session: Some(SessionRequest::Desktop),
    };
    write_message(&mut stream, &WireMessage::v1(MessageBody::Hello(hello)))
        .await
        .unwrap();
    let MessageBody::Welcome(w) = legacy_reply(&mut stream).await else {
        panic!("expected desktop welcome");
    };
    assert_eq!(w.capabilities.clipboard_policy, None);
    // Send even when denied, as an in-flight or non-compliant offer could arrive.
    let update = FileClipboardUpdate {
        update_id: "late".into(),
        source_device_id: "mac".into(),
        host_seq: None,
        items: vec![FileClipboardItem {
            item_id: 1,
            name: "sample.txt".into(),
            is_dir: false,
            size_bytes: 6,
        }],
        total_bytes: 6,
    };
    write_message(
        &mut stream,
        &WireMessage::v1(MessageBody::FileClipboardUpdate(update)),
    )
    .await
    .unwrap();
    let MessageBody::FileClipboardAck(ack) = legacy_reply(&mut stream).await else {
        panic!("expected file clipboard ack");
    };
    assert_eq!(ack.update_id, "late");
    (stream, w, ack)
}

#[tokio::test]
async fn legacy_desktop_cannot_infer_file_permission_from_a_disabled_relay() {
    for host_blocked in [false, true] {
        let mut fx = make_fixture(vec![paired_device("mac", true, true)]);
        if host_blocked {
            // An ordinary Host without a relay must honor the saved switch by itself.
            let mut state = fx.runtime.store.load_state().unwrap();
            state.clipboard_blocked = true;
            fx.runtime.store.save_state(&state).unwrap();
        } else {
            // The relay alone can withhold access while the saved switch is on.
            Arc::get_mut(&mut fx.runtime).unwrap().service_clipboard = Some(
                deskpane_host::service_clipboard::ServiceClipboard::new(false, || true),
            );
        }
        let (mut stream, w, ack) = legacy_desktop_offer(&fx).await;
        // Legacy clients can prefer saved sync over Welcome.clipboard_enabled.
        // They cannot learn about a Host denial through a live policy notice.
        assert!(!w.capabilities.clipboard_text);
        assert!(
            !w.clipboard_enabled
                && !w.capabilities.file_clipboard
                && !w.capabilities.file_clipboard_state
        );
        assert!(!ack.applied);
        assert_eq!(ack.reason.as_deref(), Some("file_clipboard_unauthorized"));

        let text = ClipboardUpdate {
            update_id: "blocked".into(),
            source_device_id: "mac".into(),
            host_seq: None,
            text: "blocked".into(),
        };
        write_message(
            &mut stream,
            &WireMessage::v1(MessageBody::ClipboardUpdate(text)),
        )
        .await
        .unwrap();
        let MessageBody::ClipboardAck(ack) = legacy_reply(&mut stream).await else {
            panic!("expected text rejection");
        };
        assert_eq!(ack.update_id, "blocked");
        assert!(!ack.applied);
        assert_eq!(ack.reason.as_deref(), Some("clipboard_sync_disabled"));

        // The separately authorized file workspace remains available.
        let (_files, reply) = open_file_transfer(fx.runtime.clone(), "mac", true).await;
        assert!(matches!(reply.body, MessageBody::Welcome(w) if w.file_transfer.is_some()));
    }
}

#[tokio::test]
async fn legacy_desktop_with_text_still_needs_file_permission() {
    for files in [false, true] {
        let mut fx = make_fixture(vec![paired_device("mac", files, true)]);
        Arc::get_mut(&mut fx.runtime).unwrap().service_clipboard = Some(
            deskpane_host::service_clipboard::ServiceClipboard::new(true, || true),
        );
        let (mut stream, w, ack) = legacy_desktop_offer(&fx).await;
        assert!(w.capabilities.clipboard_text);
        assert!(w.clipboard_enabled);
        assert!(!w.capabilities.file_clipboard_state);
        assert_eq!(w.capabilities.file_clipboard, files);
        assert_eq!(ack.applied, files);
        assert_eq!(
            ack.reason.as_deref(),
            (!files).then_some("file_clipboard_unauthorized")
        );

        let relay = fx.runtime.service_clipboard.as_ref().unwrap();
        relay.publish(relay.generation(), "shared text".into());
        assert!(matches!(legacy_reply(&mut stream).await,
            MessageBody::ClipboardUpdate(update) if update.text == "shared text"));
    }
}

#[tokio::test]
async fn file_clipboard_isolated_to_authorized_sessions_and_preserves_text_sync() {
    // 1. Unauthorized device (file_transfer_enabled = false, clipboard_enabled = true):
    //    must keep plain-text clipboard sync working, while NEVER receiving file clipboard!
    let fx_unauth = make_fixture(vec![paired_device("mac", false, true)]);
    let mut s1 = spawn_session(fx_unauth.runtime.clone());
    write_message(
        &mut s1,
        &WireMessage::v1(MessageBody::Hello(Hello {
            client_id: "mac".into(),
            client_name: "Mac".into(),
            auth_token: "mac-token".into(),
            capabilities: Capabilities {
                clipboard_text: true,
                file_clipboard: true,
                ..Default::default()
            },
            session: Some(SessionRequest::Desktop),
        })),
    )
    .await
    .unwrap();
    let MessageBody::Welcome(w1) = read_message(&mut s1).await.unwrap().unwrap().body else {
        panic!("welcome");
    };
    assert!(w1.capabilities.clipboard_text);
    assert!(!w1.capabilities.file_clipboard);

    let secret_file = fx_unauth.root_dir.path().join("confidential.txt");
    fs::write(&secret_file, b"secret").unwrap();
    fx_unauth
        .desktop
        .simulate_local_clipboard_files_copy(vec![secret_file]);
    // Also copy plain text: ONLY plain text should arrive!
    fx_unauth
        .desktop
        .simulate_local_clipboard_copy("plain text still works");

    let msg = tokio::time::timeout(Duration::from_secs(2), read_message(&mut s1))
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    match msg.body {
        MessageBody::ClipboardUpdate(cu) => assert_eq!(cu.text, "plain text still works"),
        other => panic!("unauthorized session leaked non-text clipboard: {other:?}"),
    }

    // Also client sending FileClipboardUpdate to unauthorized session must be rejected!
    write_message(
        &mut s1,
        &WireMessage::v1(MessageBody::FileClipboardUpdate(FileClipboardUpdate {
            update_id: "u-unauth".into(),
            source_device_id: "mac".into(),
            host_seq: None,
            items: vec![FileClipboardItem {
                item_id: 1,
                name: "x.txt".into(),
                is_dir: false,
                size_bytes: 1,
            }],
            total_bytes: 1,
        })),
    )
    .await
    .unwrap();
    let MessageBody::FileClipboardAck(ack) = read_message(&mut s1).await.unwrap().unwrap().body
    else {
        panic!("expected file clipboard ack");
    };
    assert!(!ack.applied);
    drop(s1);

    // 2. Authorized device (file_transfer_enabled = true, clipboard_enabled = true):
    //    receives FileClipboardUpdate and fetches via FileClipboardFetch, while text sync still works.
    let fx_auth = make_fixture(vec![paired_device("mac", true, true)]);
    let mut s2 = spawn_session(fx_auth.runtime.clone());
    write_message(
        &mut s2,
        &WireMessage::v1(MessageBody::Hello(Hello {
            client_id: "mac".into(),
            client_name: "Mac".into(),
            auth_token: "mac-token".into(),
            capabilities: Capabilities {
                clipboard_text: true,
                file_transfer: true,
                file_clipboard: true,
                ..Default::default()
            },
            session: Some(SessionRequest::Desktop),
        })),
    )
    .await
    .unwrap();
    let MessageBody::Welcome(w2) = read_message(&mut s2).await.unwrap().unwrap().body else {
        panic!("welcome");
    };
    assert!(w2.capabilities.file_clipboard);

    let shared_file = fx_auth.root_dir.path().join("共享文档.txt");
    fs::write(&shared_file, b"clipboard-file-payload").unwrap();
    fx_auth
        .desktop
        .simulate_local_clipboard_files_copy(vec![shared_file]);
    let MessageBody::FileClipboardUpdate(offer) =
        tokio::time::timeout(Duration::from_secs(2), read_message(&mut s2))
            .await
            .unwrap()
            .unwrap()
            .unwrap()
            .body
    else {
        panic!("expected FileClipboardUpdate");
    };
    assert_eq!(offer.items.len(), 1);
    assert_eq!(offer.items[0].name, "共享文档.txt");

    // Fetch the offered clipboard file over an independent file transfer session.
    let (mut ft, _) = open_file_transfer(fx_auth.runtime.clone(), "mac", true).await;
    let dl_dir = tempfile::tempdir().unwrap();
    write_message(
        &mut ft,
        &WireMessage::v1(MessageBody::FileClipboardFetch(FileClipboardFetch {
            update_id: offer.update_id.clone(),
            transfer_id: "clip-tx".into(),
            dest_dir: dl_dir.path().to_string_lossy().into_owned(),
            conflict_policy: ConflictPolicy::KeepBoth,
        })),
    )
    .await
    .unwrap();
    let MessageBody::FileTransferManifest(manifest) =
        read_message(&mut ft).await.unwrap().unwrap().body
    else {
        panic!("expected clipboard manifest");
    };
    let (mut rx, plans) = TransferReceiver::prepare(
        "clip-tx".into(),
        dl_dir.path(),
        ConflictPolicy::KeepBoth,
        None,
        manifest.entries,
    )
    .unwrap();
    write_message(
        &mut ft,
        &WireMessage::v1(MessageBody::FileTransferAccept(FileTransferAccept {
            transfer_id: "clip-tx".into(),
            accepted: true,
            resolved_entries: plans,
            error_code: None,
            error_message: None,
        })),
    )
    .await
    .unwrap();
    loop {
        match read_message(&mut ft).await.unwrap().unwrap().body {
            MessageBody::FileTransferChunk(chunk) => {
                let ack = rx.apply_chunk(&chunk);
                assert!(ack.error_code.is_none());
                write_message(&mut ft, &WireMessage::v1(MessageBody::FileTransferAck(ack)))
                    .await
                    .unwrap();
            }
            MessageBody::FileTransferComplete(done) => {
                assert!(done.success);
                break;
            }
            other => panic!("unexpected {other:?}"),
        }
    }
    assert_eq!(
        fs::read(dl_dir.path().join("共享文档.txt")).unwrap(),
        b"clipboard-file-payload"
    );

    // Plain-text clipboard update from client still works cleanly on the desktop session!
    write_message(
        &mut s2,
        &WireMessage::v1(MessageBody::ClipboardUpdate(ClipboardUpdate {
            update_id: "txt-1".into(),
            source_device_id: "mac".into(),
            host_seq: None,
            text: "保留文本同步".into(),
        })),
    )
    .await
    .unwrap();
    let MessageBody::ClipboardAck(txt_ack) = read_message(&mut s2).await.unwrap().unwrap().body
    else {
        panic!("expected text ack");
    };
    assert!(txt_ack.applied);

    // Turning off clipboard keeps the file workspace but expires the old offer.
    assert!(fx_auth
        .runtime
        .set_clipboard_enabled("mac", "mac-token", false)
        .await
        .unwrap());
    write_message(
        &mut ft,
        &WireMessage::v1(MessageBody::FileClipboardFetch(FileClipboardFetch {
            update_id: offer.update_id,
            transfer_id: "expired".into(),
            dest_dir: String::new(),
            conflict_policy: ConflictPolicy::KeepBoth,
        })),
    )
    .await
    .unwrap();
    let result = read_message(&mut ft).await.unwrap().unwrap();
    assert!(matches!(result.body, MessageBody::FileTransferComplete(done) if !done.success));
    assert_eq!(fx_auth.runtime.file_transfers.active_count(), 1);
}

#[tokio::test]
async fn congestion_pacing_shrinks_chunks_and_throttles_under_video_pressure() {
    let fx = make_fixture(vec![paired_device("mac", true, false)]);
    let mut pacer = FileTrafficPacer::new();

    // No video active -> maximum bounded chunk (48 KiB).
    let idle = pacer.next_step(fx.runtime.video_pressure.snapshot());
    assert_eq!(idle.chunk_bytes, MAX_PACED_CHUNK_BYTES);

    // Video queue rises to 25 ms -> chunk shrinks to 16 KiB and rate drops.
    fx.runtime
        .video_pressure
        .record_video_sample(25_000, 600_000, false);
    let moderate = pacer.next_step(fx.runtime.video_pressure.snapshot());
    assert_eq!(moderate.chunk_bytes, 16 * 1024);
    assert!(moderate.rate_bytes_per_sec < idle.rate_bytes_per_sec);

    // Keyframe in flight or 50 ms severe video queue -> shrinks to 8 KiB & yields.
    fx.runtime
        .video_pressure
        .record_video_sample(50_000, 900_000, true);
    let severe = pacer.next_step(fx.runtime.video_pressure.snapshot());
    assert_eq!(severe.chunk_bytes, MIN_PACED_CHUNK_BYTES);
    assert!(severe.yield_before_send >= Duration::from_millis(20));
    assert!(severe.rate_bytes_per_sec < moderate.rate_bytes_per_sec);

    // Video stops -> recovers cleanly.
    fx.runtime.video_pressure.set_video_inactive();
    let back = pacer.next_step(fx.runtime.video_pressure.snapshot());
    assert_eq!(back.chunk_bytes, MAX_PACED_CHUNK_BYTES);
    assert_eq!(back.yield_before_send, Duration::ZERO);
}

#[tokio::test]
async fn revoke_accepted_clipboard_download_only() {
    for regrant in [false, true] {
        tokio::time::timeout(Duration::from_secs(10), concurrent_downloads(regrant))
            .await
            .unwrap();
    }
}

async fn concurrent_downloads(regrant: bool) {
    let fx = make_fixture(vec![paired_device("mac", true, true)]);
    let dest = tempfile::tempdir().unwrap();
    let bytes = vec![0x51; 10 * MAX_PACED_CHUNK_BYTES];
    let copied = fx.root_dir.path().join("copied.bin");
    let manual = fx.root_dir.path().join("manual.bin");
    fs::write(&copied, &bytes).unwrap();
    fs::write(&manual, &bytes).unwrap();
    fx.runtime
        .file_clipboard_offers
        .set_offer("mac", "offer".into(), 1, vec![copied]);
    let (mut ft, _) = open_file_transfer(fx.runtime.clone(), "mac", true).await;
    let dest_dir = dest.path().to_string_lossy().into_owned();
    let requests = [
        MessageBody::FileClipboardFetch(FileClipboardFetch {
            transfer_id: "clip".into(),
            update_id: "offer".into(),
            dest_dir: dest_dir.clone(),
            conflict_policy: ConflictPolicy::KeepBoth,
        }),
        MessageBody::FileTransferStart(FileTransferStart {
            transfer_id: "normal".into(),
            direction: FileTransferDirection::Download,
            source_path: manual.to_string_lossy().into_owned(),
            dest_dir,
            conflict_policy: ConflictPolicy::KeepBoth,
            resume_token: None,
            entries: vec![],
        }),
    ];
    let mut receivers = std::collections::HashMap::new();
    let mut accepts = Vec::new();
    for request in requests {
        write_message(&mut ft, &WireMessage::v1(request))
            .await
            .unwrap();
        let MessageBody::FileTransferManifest(manifest) =
            read_message(&mut ft).await.unwrap().unwrap().body
        else {
            panic!("expected manifest");
        };
        let id = manifest.transfer_id;
        let (rx, plans) = TransferReceiver::prepare(
            id.clone(),
            dest.path(),
            ConflictPolicy::KeepBoth,
            None,
            manifest.entries,
        )
        .unwrap();
        receivers.insert(id.clone(), rx);
        accepts.push(MessageBody::FileTransferAccept(FileTransferAccept {
            transfer_id: id,
            accepted: true,
            resolved_entries: plans,
            error_code: None,
            error_message: None,
        }));
    }
    for accept in accepts {
        write_message(&mut ft, &WireMessage::v1(accept))
            .await
            .unwrap();
    }
    // Exhaust both four-chunk windows. A fifth chunk can only be
    // produced after an ACK, which we withhold until after withdrawal.
    let mut acks = Vec::new();
    for _ in 0..8 {
        let MessageBody::FileTransferChunk(chunk) =
            read_message(&mut ft).await.unwrap().unwrap().body
        else {
            panic!("expected chunk");
        };
        let ack = receivers
            .get_mut(&chunk.transfer_id)
            .unwrap()
            .apply_chunk(&chunk);
        assert!(ack.error_code.is_none() && !ack.completed);
        acks.push(ack);
    }
    assert_eq!(acks.iter().filter(|a| a.transfer_id == "clip").count(), 4);
    assert!(fx
        .runtime
        .set_clipboard_enabled("mac", "mac-token", false)
        .await
        .unwrap());
    if regrant {
        assert!(fx
            .runtime
            .set_clipboard_enabled("mac", "mac-token", true)
            .await
            .unwrap());
        fx.runtime
            .file_clipboard_offers
            .set_offer("mac", "next".into(), 1, vec![manual]);
    }
    for ack in acks {
        write_message(&mut ft, &WireMessage::v1(MessageBody::FileTransferAck(ack)))
            .await
            .unwrap();
    }
    while !receivers.is_empty() {
        match read_message(&mut ft).await.unwrap().unwrap().body {
            MessageBody::FileTransferChunk(chunk) => {
                assert_eq!(
                    chunk.transfer_id, "normal",
                    "new chunk after revocation at offset {}",
                    chunk.offset
                );
                let ack = receivers.get_mut("normal").unwrap().apply_chunk(&chunk);
                assert!(ack.error_code.is_none());
                write_message(&mut ft, &WireMessage::v1(MessageBody::FileTransferAck(ack)))
                    .await
                    .unwrap();
            }
            MessageBody::FileTransferComplete(done) => {
                assert_eq!(done.success, done.transfer_id == "normal");
                assert!(receivers.remove(&done.transfer_id).is_some());
            }
            other => panic!("unexpected response {other:?}"),
        }
    }
    assert_eq!(fs::read(dest.path().join("manual.bin")).unwrap(), bytes);
    assert!(!dest.path().join("copied.bin").exists());
}
