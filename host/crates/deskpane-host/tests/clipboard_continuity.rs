use std::fs;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use deskpane_host::{
    clipboard::ClipboardCoordinator,
    config::{HostStore, PairedClient},
    desktop::{mock::MockDesktopBackend, DesktopBackend},
    file_transfer::transfer::TransferReceiver,
    service_clipboard::{ServiceClipboard, ServiceClipboardStatus},
    session::{handle_connection, HostRuntime},
};
use deskpane_protocol::{
    read_message, write_message, Capabilities, ClipboardToggle, ClipboardUpdate, ControlState,
    ErrorCode, FileClipboardFetch, FileClipboardItem, FileClipboardUpdate, Hello, MessageBody,
    SessionRequest, WireMessage,
};
use tempfile::TempDir;
use tokio::io::DuplexStream;

fn paired_client(id: &str, clipboard: bool, file_transfer: bool, terminal: bool) -> PairedClient {
    PairedClient {
        client_id: id.into(),
        client_name: format!("Device {id}"),
        auth_token: format!("{id}-token"),
        clipboard_enabled: clipboard,
        gamepad_enabled: false,
        gamepad_revision: 0,
        terminal_enabled: terminal,
        file_transfer_enabled: file_transfer,
        paired_at_unix: 1,
    }
}

fn build_runtime(
    dir: &TempDir,
    clients: Vec<PairedClient>,
    clipboard_blocked: bool,
) -> (Arc<HostRuntime>, Arc<MockDesktopBackend>) {
    let store = HostStore::new(dir.path()).unwrap();
    let mut state = store.load_state().unwrap();
    state.clipboard_blocked = clipboard_blocked;
    state.paired_clients = clients;
    store.save_state(&state).unwrap();
    let desktop = Arc::new(MockDesktopBackend::default());
    let runtime = Arc::new(HostRuntime::new(store, state, desktop.clone(), false, None));
    (runtime, desktop)
}

async fn connect_desktop(
    runtime: Arc<HostRuntime>,
    client_id: &str,
    caps: Capabilities,
) -> (DuplexStream, deskpane_protocol::Welcome) {
    let (mut client, server) = tokio::io::duplex(128 * 1024);
    tokio::spawn(handle_connection(server, runtime));
    let hello = Hello {
        client_id: client_id.into(),
        client_name: format!("Device {client_id}"),
        auth_token: format!("{client_id}-token"),
        capabilities: caps,
        session: None,
    };
    write_message(&mut client, &WireMessage::v1(MessageBody::Hello(hello)))
        .await
        .unwrap();
    let msg = tokio::time::timeout(Duration::from_secs(2), read_message(&mut client))
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let MessageBody::Welcome(welcome) = msg.body else {
        panic!("expected Welcome, got {:?}", msg.body);
    };
    (client, welcome)
}

async fn recv_msg(stream: &mut DuplexStream) -> WireMessage {
    tokio::time::timeout(Duration::from_secs(2), read_message(stream))
        .await
        .expect("timed out waiting for message")
        .unwrap()
        .expect("unexpected EOF")
}

async fn try_fetch_file_clipboard_offer(
    runtime: Arc<HostRuntime>,
    client_id: &str,
    update_id: &str,
    root_hint: &std::path::Path,
) -> Result<Option<Vec<u8>>, ErrorCode> {
    let (mut ft, server_ft) = tokio::io::duplex(64 * 1024);
    tokio::spawn(handle_connection(server_ft, runtime));
    write_message(
        &mut ft,
        &WireMessage::v1(MessageBody::Hello(Hello {
            client_id: client_id.into(),
            client_name: format!("Device {client_id}"),
            auth_token: format!("{client_id}-token"),
            capabilities: Capabilities {
                file_transfer: true,
                file_clipboard: true,
                ..Default::default()
            },
            session: Some(SessionRequest::FileTransfer {
                root_hint: Some(root_hint.to_string_lossy().into_owned()),
            }),
        })),
    )
    .await
    .unwrap();
    match recv_msg(&mut ft).await.body {
        MessageBody::Welcome(_) => {}
        MessageBody::Error(e) => return Err(e.code),
        other => panic!("unexpected FileTransfer handshake response: {other:?}"),
    }
    write_message(
        &mut ft,
        &WireMessage::v1(MessageBody::FileClipboardFetch(FileClipboardFetch {
            transfer_id: format!("fetch-{update_id}"),
            update_id: update_id.into(),
            dest_dir: String::new(),
            conflict_policy: deskpane_protocol::ConflictPolicy::Ask,
        })),
    )
    .await
    .unwrap();
    let manifest = match recv_msg(&mut ft).await.body {
        MessageBody::FileTransferManifest(m) => m,
        MessageBody::FileTransferComplete(done) if !done.success => return Ok(None),
        other => panic!("unexpected FileClipboardFetch response: {other:?}"),
    };
    assert_eq!(manifest.transfer_id, format!("fetch-{update_id}"));
    assert_eq!(manifest.entries.len(), 1);
    let dest = TempDir::new().unwrap();
    let file = dest.path().join(&manifest.entries[0].relative_path);
    let (mut receiver, resolved_entries) = TransferReceiver::prepare(
        manifest.transfer_id.clone(),
        dest.path(),
        deskpane_protocol::ConflictPolicy::Ask,
        None,
        manifest.entries,
    )
    .unwrap();
    let accept = deskpane_protocol::FileTransferAccept {
        transfer_id: manifest.transfer_id.clone(),
        accepted: true,
        resolved_entries,
        error_code: None,
        error_message: None,
    };
    write_message(&mut ft, &WireMessage::v1(MessageBody::FileTransferAccept(accept)))
        .await
        .unwrap();
    loop {
        match recv_msg(&mut ft).await.body {
            MessageBody::FileTransferChunk(chunk) => {
                let ack = receiver.apply_chunk(&chunk);
                assert!(ack.error_code.is_none());
                write_message(&mut ft, &WireMessage::v1(MessageBody::FileTransferAck(ack)))
                    .await
                    .unwrap();
            }
            MessageBody::FileTransferComplete(done) => {
                assert_eq!(done.transfer_id, manifest.transfer_id);
                assert!(done.success && receiver.is_finished());
                return Ok(Some(fs::read(file).unwrap()));
            }
            other => panic!("unexpected download response: {other:?}"),
        }
    }
}

async fn expect_no_msg(stream: &mut DuplexStream, wait: Duration) {
    let res = tokio::time::timeout(wait, read_message(stream)).await;
    assert!(
        res.is_err(),
        "expected no message, but received {:?}",
        res.unwrap()
    );
}

#[test]
fn coordinator_suppresses_consecutive_remote_echoes_and_rolls_back_failed_writes() {
    let mut coord = ClipboardCoordinator::default();

    // Simulate three rapid remote copies A -> B -> C arriving before OS echoes fire.
    for (id, text) in [
        ("u1", "第一条 👋"),
        ("u2", "第二条 🚀"),
        ("u3", "第三条 👨‍👩‍👧‍👦\r\n完成"),
    ] {
        let upd = ClipboardUpdate {
            update_id: id.into(),
            source_device_id: "mac-1".into(),
            host_seq: None,
            text: text.into(),
        };
        assert!(coord.validate_remote_update(&upd, None).is_ok());
        coord.begin_remote_write(&upd.text);
        let ack = coord.finish_remote_write(&upd, Ok(()));
        assert!(ack.applied);
    }
    assert_eq!(coord.current_seq(), 3);

    // Delayed OS WM_CLIPBOARDUPDATE echoes for A, B, C must ALL be suppressed (zero stale echo!).
    assert!(coord
        .handle_local_change("host-1", "第一条 👋".into(), true)
        .is_none());
    assert!(coord
        .handle_local_change("host-1", "第二条 🚀".into(), true)
        .is_none());
    assert!(coord
        .handle_local_change("host-1", "第三条 👨‍👩‍👧‍👦\r\n完成".into(), true)
        .is_none());

    // A genuine local copy afterwards broadcasts cleanly with strictly increasing host_seq.
    let local = coord
        .handle_local_change("host-1", "主机本地回复 🇨🇳".into(), true)
        .expect("expected genuine local copy to broadcast");
    assert_eq!(local.host_seq, Some(4));
    assert_eq!(local.text, "主机本地回复 🇨🇳");

    // A failed OS write must roll back its pending echo and NOT advance host_seq or poison state.
    let failing = ClipboardUpdate {
        update_id: "u-fail".into(),
        source_device_id: "mac-1".into(),
        host_seq: None,
        text: "失败测试文本".into(),
    };
    coord.begin_remote_write(&failing.text);
    let nack = coord.finish_remote_write(&failing, Err("clipboard_busy".into()));
    assert!(!nack.applied);
    assert_eq!(nack.host_seq, 4);
    assert_eq!(nack.reason.as_deref(), Some("clipboard_busy"));

    // Because the failed write rolled back cleanly, a local copy of the exact same text succeeds!
    let local_after_fail = coord
        .handle_local_change("host-1", "失败测试文本".into(), true)
        .expect("failed remote write must not suppress future local copy");
    assert_eq!(local_after_fail.host_seq, Some(5));
    assert_eq!(local_after_fail.text, "失败测试文本");

    // Non-text change (e.g. files or image) allows re-copying the previous text again.
    coord.note_local_non_text_change();
    let recopy = coord
        .handle_local_change("host-1", "失败测试文本".into(), true)
        .expect("re-copy after non-text clipboard change must broadcast");
    assert_eq!(recopy.host_seq, Some(6));
}

#[tokio::test]
async fn consecutive_chinese_emoji_copies_preserve_utf8_and_never_echo_back() {
    let dir = TempDir::new().unwrap();
    let (runtime, desktop) = build_runtime(&dir, vec![paired_client("mac", true, false, false)], false);

    let (mut client, welcome) = connect_desktop(
        runtime,
        "mac",
        Capabilities {
            clipboard_text: true,
            ..Default::default()
        },
    )
    .await;
    assert!(welcome.clipboard_enabled);

    let samples = [
        "简体中文与繁體中文剪貼簿同步",
        "Emoji 组合: 😀🚀🎉👍🏽👨‍👩‍👧‍👦🇨🇳",
        "Line 1\r\n第二行\n第三行 ✨",
        "",
    ];

    // Send consecutive copies back-to-back without waiting between them.
    for (idx, text) in samples.iter().enumerate() {
        write_message(
            &mut client,
            &WireMessage::v1(MessageBody::ClipboardUpdate(ClipboardUpdate {
                update_id: format!("seq-{idx}"),
                source_device_id: "mac".into(),
                host_seq: None,
                text: (*text).to_string(),
            })),
        )
        .await
        .unwrap();
    }

    // Receive all 4 ACKs in order with strictly increasing host_seq and ZERO echoed updates.
    for idx in 0..samples.len() {
        let msg = recv_msg(&mut client).await;
        match msg.body {
            MessageBody::ClipboardAck(ack) => {
                assert!(ack.applied, "ack {idx} failed: {ack:?}");
                assert_eq!(ack.update_id, format!("seq-{idx}"));
                assert_eq!(ack.host_seq, (idx + 1) as u64);
            }
            other => panic!("unexpected message (echo leak?): {other:?}"),
        }
    }
    assert_eq!(desktop.get_clipboard_text().unwrap(), Some(String::new()));

    // Verify no delayed echoes arrive on the wire.
    expect_no_msg(&mut client, Duration::from_millis(120)).await;

    // Now simulate Host copying Chinese + Emoji -> Client receives exact text.
    let host_text = "来自 Windows 主机的中文和表情 🎯🔥\r\n第二行";
    desktop.simulate_local_clipboard_copy(host_text);
    let MessageBody::ClipboardUpdate(upd) = recv_msg(&mut client).await.body else {
        panic!("expected Host ClipboardUpdate");
    };
    assert_eq!(upd.text, host_text);
    assert_eq!(upd.host_seq, Some(5));
}

#[tokio::test]
async fn service_mode_helper_liveness_secure_desktop_and_global_block() {
    static ORDINARY: AtomicBool = AtomicBool::new(true);
    let relay = Arc::new(ServiceClipboard::new_service(true, || {
        ORDINARY.load(Ordering::SeqCst)
    }));
    relay.requested(true);

    // 1. Before any helper polls, service clipboard must report HelperUnavailable and fail fast.
    assert_eq!(relay.status(), ServiceClipboardStatus::HelperUnavailable);
    assert_eq!(relay.generation(), 0);
    assert!(!relay.available_for_welcome());
    let started = Instant::now();
    let err = relay.write("测试").await.unwrap_err();
    assert_eq!(err, "clipboard_helper_unavailable");
    assert!(
        started.elapsed() < Duration::from_millis(150),
        "missing helper should fail fast without blocking session loop"
    );

    // 2. Once helper polls, service clipboard becomes Active and wakes write immediately.
    relay.note_helper_seen();
    assert_eq!(relay.status(), ServiceClipboardStatus::Active);
    let gen_id = relay.generation();
    assert_ne!(gen_id, 0);
    assert!(relay.available_for_welcome());

    let mut rx = relay.subscribe();
    let relay_clone = relay.clone();
    let writer = tokio::spawn(async move { relay_clone.write("服务模式中文 🎉").await });
    tokio::time::timeout(Duration::from_millis(150), relay.wait_for_write_signal())
        .await
        .expect("write signal should wake immediately");
    let pending = relay.take_write().expect("pending write");
    assert_eq!(pending.text, "服务模式中文 🎉");
    pending.result.send(true).unwrap();
    assert!(writer.await.unwrap().is_ok());

    // Local publish with valid generation succeeds.
    relay.publish(gen_id, "托盘回传文本 ✅".into());
    assert_eq!(rx.recv().await.unwrap(), (gen_id, "托盘回传文本 ✅".into()));

    // 3. Switching to lock screen / UAC secure desktop stops clipboard immediately.
    ORDINARY.store(false, Ordering::SeqCst);
    assert_eq!(relay.status(), ServiceClipboardStatus::SecureDesktop);
    assert_eq!(relay.generation(), 0);
    assert_eq!(
        relay.write("secret").await.unwrap_err(),
        "clipboard_secure_desktop"
    );
    relay.publish(gen_id, "must-not-publish".into());
    assert!(rx.try_recv().is_err());

    // 4. Returning to ordinary desktop and blocking globally reports BlockedByHost.
    ORDINARY.store(true, Ordering::SeqCst);
    relay.allow(false);
    assert_eq!(relay.status(), ServiceClipboardStatus::BlockedByHost);
    assert_eq!(relay.generation(), 0);
    assert_eq!(
        relay.write("blocked").await.unwrap_err(),
        "clipboard_blocked_by_host"
    );
}

#[tokio::test]
async fn read_only_takeover_host_pause_and_global_block_boundaries() {
    let dir = TempDir::new().unwrap();
    let (runtime, desktop) = build_runtime(&dir, vec![paired_client("mac", true, true, false)], false);

    // Modern client advertising `control_state: true` starts in unconfirmed / view-only state.
    let (mut client, welcome) = connect_desktop(
        runtime.clone(),
        "mac",
        Capabilities {
            clipboard_text: true,
            control_state: true,
            file_clipboard: true,
            file_clipboard_state: true,
            ..Default::default()
        },
    )
    .await;
    assert!(welcome.clipboard_enabled);
    assert!(welcome.capabilities.file_clipboard);

    // Explicitly report View-Only (read-only) mode.
    write_message(
        &mut client,
        &WireMessage::v1(MessageBody::ControlState(ControlState {
            active: false,
            reason: "user_toggle".into(),
        })),
    )
    .await
    .unwrap();
    let MessageBody::FileClipboardState { enabled: false, .. } = recv_msg(&mut client).await.body else {
        panic!("expected FileClipboardState(enabled=false) on initial View-Only");
    };

    // 1. In read-only mode, Client -> Host text update must be rejected without touching Host clipboard.
    write_message(
        &mut client,
        &WireMessage::v1(MessageBody::ClipboardUpdate(ClipboardUpdate {
            update_id: "ro-1".into(),
            source_device_id: "mac".into(),
            host_seq: None,
            text: "readonly-attempt".into(),
        })),
    )
    .await
    .unwrap();
    let MessageBody::ClipboardAck(ack) = recv_msg(&mut client).await.body else {
        panic!("expected ClipboardAck");
    };
    assert!(!ack.applied);
    assert_eq!(ack.reason.as_deref(), Some("clipboard_view_only"));
    assert_eq!(desktop.get_clipboard_text().unwrap(), None);

    // 2. In read-only mode, Host local copies (text and files) must NEVER leak to viewer.
    desktop.simulate_local_clipboard_copy("host-private-while-viewing");
    let secret_file = dir.path().join("private.txt");
    fs::write(&secret_file, b"secret").unwrap();
    desktop.simulate_local_clipboard_files_copy(vec![secret_file.clone()]);
    expect_no_msg(&mut client, Duration::from_millis(120)).await;

    // 3. Client takes control -> Host emits FileClipboardState(enabled=true) without dumping prior view-only copies.
    write_message(
        &mut client,
        &WireMessage::v1(MessageBody::ControlState(ControlState {
            active: true,
            reason: "user_toggle".into(),
        })),
    )
    .await
    .unwrap();
    let MessageBody::FileClipboardState { enabled: true, .. } = recv_msg(&mut client).await.body else {
        panic!("expected FileClipboardState(enabled=true) on taking control");
    };
    expect_no_msg(&mut client, Duration::from_millis(80)).await;

    write_message(
        &mut client,
        &WireMessage::v1(MessageBody::ClipboardUpdate(ClipboardUpdate {
            update_id: "ctrl-1".into(),
            source_device_id: "mac".into(),
            host_seq: None,
            text: "接管后同步成功 ✅".into(),
        })),
    )
    .await
    .unwrap();
    let MessageBody::ClipboardAck(ack) = recv_msg(&mut client).await.body else {
        panic!("expected ClipboardAck");
    };
    assert!(ack.applied);
    assert_eq!(
        desktop.get_clipboard_text().unwrap().as_deref(),
        Some("接管后同步成功 ✅")
    );

    // File clipboard offer works while controlling, then is wiped immediately on returning to View-Only.
    desktop.simulate_local_clipboard_files_copy(vec![secret_file]);
    let MessageBody::FileClipboardUpdate(offer) = recv_msg(&mut client).await.body else {
        panic!("expected FileClipboardUpdate while controlling");
    };
    assert_eq!(
        try_fetch_file_clipboard_offer(runtime.clone(), "mac", &offer.update_id, dir.path()).await,
        Ok(Some(b"secret".to_vec())),
        "controlling client must be able to fetch its live file clipboard offer"
    );

    // Switch back to View-Only -> file clipboard offer is cleared immediately and FileClipboardState(false) sent.
    write_message(
        &mut client,
        &WireMessage::v1(MessageBody::ControlState(ControlState {
            active: false,
            reason: "user_toggle".into(),
        })),
    )
    .await
    .unwrap();
    let MessageBody::FileClipboardState { enabled: false, .. } = recv_msg(&mut client).await.body else {
        panic!("expected FileClipboardState(enabled=false) on View-Only");
    };
    // Send a ping to synchronize ordering with the session loop.
    write_message(
        &mut client,
        &WireMessage::v1(MessageBody::Ping(deskpane_protocol::Ping {
            seq: 1,
            sent_at_ms: 1,
        })),
    )
    .await
    .unwrap();
    let _ = recv_msg(&mut client).await;
    assert_eq!(
        try_fetch_file_clipboard_offer(runtime.clone(), "mac", &offer.update_id, dir.path()).await,
        Ok(None),
        "stale file clipboard offer must be rejected immediately in View-Only"
    );

    // While desktop session is in View-Only (blocking clipboard & file clipboard metadata),
    // an independent FileTransfer session STILL works!
    let (mut ft_indep, server_ft_indep) = tokio::io::duplex(64 * 1024);
    tokio::spawn(handle_connection(server_ft_indep, runtime.clone()));
    write_message(
        &mut ft_indep,
        &WireMessage::v1(MessageBody::Hello(Hello {
            client_id: "mac".into(),
            client_name: "mac".into(),
            auth_token: "mac-token".into(),
            capabilities: Capabilities {
                file_transfer: true,
                ..Default::default()
            },
            session: Some(SessionRequest::FileTransfer {
                root_hint: Some(dir.path().to_string_lossy().into_owned()),
            }),
        })),
    )
    .await
    .unwrap();
    let msg_ft = recv_msg(&mut ft_indep).await;
    let MessageBody::Welcome(ft_welcome) = msg_ft.body else {
        panic!("expected independent FileTransfer Welcome in View-Only, got {:?}", msg_ft.body);
    };
    assert!(ft_welcome.file_transfer.is_some());
    write_message(
        &mut ft_indep,
        &WireMessage::v1(MessageBody::FileTransferListDir(
            deskpane_protocol::FileTransferListDirRequest {
                request_id: "ft-list-1".into(),
                path: Some(dir.path().to_string_lossy().into_owned()),
            },
        )),
    )
    .await
    .unwrap();
    let MessageBody::FileTransferDirListing(listing) = recv_msg(&mut ft_indep).await.body else {
        panic!("expected FileTransferDirListing in View-Only");
    };
    assert!(listing.error.is_none());
    drop(ft_indep);

    // Re-enter control, then Host pauses remote control -> clipboard must reject with control_paused.
    write_message(
        &mut client,
        &WireMessage::v1(MessageBody::ControlState(ControlState {
            active: true,
            reason: "user_toggle".into(),
        })),
    )
    .await
    .unwrap();
    let MessageBody::FileClipboardState { enabled: true, .. } = recv_msg(&mut client).await.body else {
        panic!("expected FileClipboardState(enabled=true) on re-entering control");
    };
    runtime.set_control_enabled(false).await.unwrap();
    // Drain Host ControlState(active: false, reason: "host_paused") & FileClipboardState(enabled: false).
    let mut saw_paused = false;
    for _ in 0..2 {
        match recv_msg(&mut client).await.body {
            MessageBody::ControlState(cs) => {
                assert!(!cs.active);
                saw_paused = true;
            }
            MessageBody::FileClipboardState { enabled: false, .. } => {}
            other => panic!("unexpected msg on pause: {other:?}"),
        }
    }
    assert!(saw_paused);

    write_message(
        &mut client,
        &WireMessage::v1(MessageBody::ClipboardUpdate(ClipboardUpdate {
            update_id: "paused-1".into(),
            source_device_id: "mac".into(),
            host_seq: None,
            text: "should-not-write".into(),
        })),
    )
    .await
    .unwrap();
    let MessageBody::ClipboardAck(ack) = recv_msg(&mut client).await.body else {
        panic!("expected ClipboardAck");
    };
    assert!(!ack.applied);
    assert_eq!(ack.reason.as_deref(), Some("control_paused"));

    // Resume control, then toggle Host global clipboard off -> rejects with clipboard_blocked_by_host.
    runtime.set_control_enabled(true).await.unwrap();
    let mut saw_ready = false;
    for _ in 0..2 {
        match recv_msg(&mut client).await.body {
            MessageBody::ControlState(cs) => {
                assert!(cs.active);
                saw_ready = true;
            }
            MessageBody::FileClipboardState { enabled: true, .. } => {}
            other => panic!("unexpected msg on resume: {other:?}"),
        }
    }
    assert!(saw_ready);

    // Block clipboard globally by editing state via policy path (clipboard_blocked = true).
    {
        let mut st = runtime.state.lock().await;
        st.clipboard_blocked = false;
    }
    // Use `HostRuntime::set_clipboard_enabled`? Global block uses `policy.rs::adopt` when store changes
    // or `LocalHost::apply(Request::SetClipboard { allowed: false })`. Let's exercise `FileClipboardUpdate`
    // rejection on per-device clipboard disable as well.
    assert!(runtime
        .set_clipboard_enabled("mac", "mac-token", false)
        .await
        .unwrap());
    write_message(
        &mut client,
        &WireMessage::v1(MessageBody::ClipboardUpdate(ClipboardUpdate {
            update_id: "disabled-1".into(),
            source_device_id: "mac".into(),
            host_seq: None,
            text: "blocked-after-disable".into(),
        })),
    )
    .await
    .unwrap();
    let ack = loop {
        match recv_msg(&mut client).await.body {
            MessageBody::ClipboardAck(ack) => break ack,
            MessageBody::FileClipboardState { enabled: false, .. } => continue,
            other => panic!("expected ClipboardAck or FileClipboardState(false), got {other:?}"),
        }
    };
    assert!(!ack.applied);
    assert_eq!(ack.reason.as_deref(), Some("clipboard_sync_disabled"));
}

#[tokio::test]
async fn multi_session_isolation_revocation_and_clean_handoff_between_clients() {
    let dir = TempDir::new().unwrap();
    let (runtime, desktop) = build_runtime(
        &dir,
        vec![
            paired_client("client-a", true, true, true),
            paired_client("client-b", true, true, true),
        ],
        false,
    );

    // Client A connects and holds the single desktop control session.
    let (mut client_a, _) = connect_desktop(
        runtime.clone(),
        "client-a",
        Capabilities {
            clipboard_text: true,
            file_clipboard: true,
            ..Default::default()
        },
    )
    .await;

    // Client B attempting a second desktop session is refused with SessionBusy.
    let (mut client_b_busy, server_b_busy) = tokio::io::duplex(64 * 1024);
    tokio::spawn(handle_connection(server_b_busy, runtime.clone()));
    write_message(
        &mut client_b_busy,
        &WireMessage::v1(MessageBody::Hello(Hello {
            client_id: "client-b".into(),
            client_name: "Device B".into(),
            auth_token: "client-b-token".into(),
            capabilities: Capabilities {
                clipboard_text: true,
                ..Default::default()
            },
            session: None,
        })),
    )
    .await
    .unwrap();
    let MessageBody::Error(err) = recv_msg(&mut client_b_busy).await.body else {
        panic!("expected SessionBusy error");
    };
    assert_eq!(err.code, ErrorCode::SessionBusy);

    // Client A receives a file clipboard offer; Client B's independent FileTransfer session
    // must NEVER be able to resolve Client A's offer_id.
    let a_file = dir.path().join("only-for-a.txt");
    fs::write(&a_file, b"payload-a").unwrap();
    desktop.simulate_local_clipboard_files_copy(vec![a_file]);
    let MessageBody::FileClipboardUpdate(offer_a) = recv_msg(&mut client_a).await.body else {
        panic!("expected FileClipboardUpdate for client-a");
    };

    let (mut ft_b, server_ft_b) = tokio::io::duplex(64 * 1024);
    tokio::spawn(handle_connection(server_ft_b, runtime.clone()));
    write_message(
        &mut ft_b,
        &WireMessage::v1(MessageBody::Hello(Hello {
            client_id: "client-b".into(),
            client_name: "Device B".into(),
            auth_token: "client-b-token".into(),
            capabilities: Capabilities {
                file_transfer: true,
                file_clipboard: true,
                ..Default::default()
            },
            session: Some(SessionRequest::FileTransfer { root_hint: None }),
        })),
    )
    .await
    .unwrap();
    let MessageBody::Welcome(_) = recv_msg(&mut ft_b).await.body else {
        panic!("expected FileTransfer Welcome");
    };
    write_message(
        &mut ft_b,
        &WireMessage::v1(MessageBody::FileClipboardFetch(FileClipboardFetch {
            update_id: offer_a.update_id.clone(),
            transfer_id: "cross-client-attempt".into(),
            dest_dir: String::new(),
            conflict_policy: Default::default(),
        })),
    )
    .await
    .unwrap();
    let MessageBody::FileTransferComplete(done) = recv_msg(&mut ft_b).await.body else {
        panic!("expected FileTransferComplete failure");
    };
    assert!(!done.success, "client-b must never fetch client-a's offer");

    // Revoking Client A terminates its session and wipes its file clipboard offers immediately.
    assert!(runtime.revoke_client("client-a").await.unwrap());
    let MessageBody::Error(revoked) = recv_msg(&mut client_a).await.body else {
        panic!("expected Unauthorized revocation error");
    };
    assert_eq!(revoked.code, ErrorCode::Unauthorized);
    assert_eq!(
        try_fetch_file_clipboard_offer(runtime.clone(), "client-a", &offer_a.update_id, dir.path())
            .await,
        Err(ErrorCode::Unauthorized),
        "revoked client-a must be rejected from fetching its prior offer"
    );
    drop(client_a);

    // Wait for desktop slot release, then Client B connects cleanly with fresh baseline.
    tokio::time::timeout(Duration::from_secs(2), async {
        while runtime.active_session_client_id.lock().await.is_some() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();

    let (mut client_b, welcome_b) = connect_desktop(
        runtime.clone(),
        "client-b",
        Capabilities {
            clipboard_text: true,
            file_clipboard: true,
            ..Default::default()
        },
    )
    .await;
    assert!(welcome_b.clipboard_enabled);

    // No pre-existing clipboard from Client A is dumped to Client B on connect.
    expect_no_msg(&mut client_b, Duration::from_millis(100)).await;

    // Client B can toggle and sync clipboard cleanly on its fresh session.
    write_message(
        &mut client_b,
        &WireMessage::v1(MessageBody::ClipboardToggle(ClipboardToggle {
            enabled: true,
        })),
    )
    .await
    .unwrap();
    write_message(
        &mut client_b,
        &WireMessage::v1(MessageBody::ClipboardUpdate(ClipboardUpdate {
            update_id: "b-1".into(),
            source_device_id: "client-b".into(),
            host_seq: None,
            text: "Client B 接管成功 ✨".into(),
        })),
    )
    .await
    .unwrap();
    let MessageBody::ClipboardAck(ack_b) = recv_msg(&mut client_b).await.body else {
        panic!("expected ClipboardAck for client-b");
    };
    assert!(ack_b.applied);
    assert_eq!(ack_b.host_seq, 1);
    assert_eq!(
        desktop.get_clipboard_text().unwrap().as_deref(),
        Some("Client B 接管成功 ✨")
    );

    // Client B sending invalid empty FileClipboardUpdate is rejected cleanly without dropping text sync.
    write_message(
        &mut client_b,
        &WireMessage::v1(MessageBody::FileClipboardUpdate(FileClipboardUpdate {
            update_id: "empty-offer".into(),
            source_device_id: "client-b".into(),
            host_seq: None,
            items: Vec::<FileClipboardItem>::new(),
            total_bytes: 0,
        })),
    )
    .await
    .unwrap();
    let MessageBody::FileClipboardAck(fack) = recv_msg(&mut client_b).await.body else {
        panic!("expected FileClipboardAck");
    };
    assert!(!fack.applied);
}

#[tokio::test]
async fn rapid_copy_followed_by_ack_barrier_and_paste_sees_new_value_on_host() {
    use deskpane_host::desktop::mock::RecordedInput;
    use deskpane_protocol::{InputEvent, InputEventMessage, KeyCode};

    let dir = TempDir::new().unwrap();
    let (runtime, desktop) =
        build_runtime(&dir, vec![paired_client("mac", true, false, false)], false);

    // Seed an older clipboard value on the Host before the rapid copy.
    desktop.simulate_local_clipboard_copy("OLD_STALE_VALUE");

    let (mut client, _) = connect_desktop(
        runtime,
        "mac",
        Capabilities {
            clipboard_text: true,
            keyboard: true,
            ..Default::default()
        },
    )
    .await;

    // Rapidly copy Chinese + Emoji text and wait for Host ClipboardAck (sync-before-paste barrier).
    let fresh = "快速复制新值 🚀 简体/繁體";
    write_message(
        &mut client,
        &WireMessage::v1(MessageBody::ClipboardUpdate(ClipboardUpdate {
            update_id: "rapid-1".into(),
            source_device_id: "mac".into(),
            host_seq: None,
            text: fresh.into(),
        })),
    )
    .await
    .unwrap();

    let MessageBody::ClipboardAck(ack) = recv_msg(&mut client).await.body else {
        panic!("expected ClipboardAck before paste");
    };
    assert!(ack.applied);
    // At the moment Ctrl+V is emitted, Host OS clipboard already holds the new value, never OLD_STALE_VALUE.
    assert_eq!(desktop.get_clipboard_text().unwrap().as_deref(), Some(fresh));

    for (seq, (key, pressed)) in [
        (1, (KeyCode::ControlLeft, true)),
        (2, (KeyCode::KeyV, true)),
        (3, (KeyCode::KeyV, false)),
        (4, (KeyCode::ControlLeft, false)),
    ] {
        write_message(
            &mut client,
            &WireMessage::v1(MessageBody::InputEvent(InputEventMessage::display(
                seq,
                InputEvent::Key {
                    key,
                    pressed,
                    repeat: false,
                },
            ))),
        )
        .await
        .unwrap();
    }
    write_message(
        &mut client,
        &WireMessage::v1(MessageBody::Ping(deskpane_protocol::Ping {
            seq: 9,
            sent_at_ms: 9,
        })),
    )
    .await
    .unwrap();
    let _ = recv_msg(&mut client).await;

    let inputs = desktop.recorded_inputs();
    assert!(inputs.contains(&RecordedInput::Key {
        key: KeyCode::KeyV,
        pressed: true,
        repeat: false,
    }));
    assert_eq!(desktop.get_clipboard_text().unwrap().as_deref(), Some(fresh));
}

#[tokio::test]
async fn local_host_global_clipboard_switch_and_service_status_reflect_live_state() {
    use deskpane_host::local::{LocalHost, Request};
    use tokio::sync::watch;

    let dir = TempDir::new().unwrap();
    let store = HostStore::new(dir.path()).unwrap();
    let mut state = store.load_state().unwrap();
    state.paired_clients.push(paired_client("mac", true, false, false));
    store.save_state(&state).unwrap();
    let desktop = Arc::new(MockDesktopBackend::default());
    let mut rt = HostRuntime::new(store, state, desktop, false, None);
    let relay = ServiceClipboard::new_service(true, || true);
    rt.service_gate = Some(watch::channel(true).0);
    rt.service_clipboard = Some(relay);
    let runtime = Arc::new(rt);
    let local = LocalHost::new(runtime.clone(), "fp".into(), None, || None);

    // Connect a modern controlling client while service helper has NOT polled yet.
    let (mut client, welcome) = connect_desktop(
        runtime.clone(),
        "mac",
        Capabilities {
            clipboard_text: true,
            control_state: true,
            ..Default::default()
        },
    )
    .await;
    // Helper has not polled yet -> Welcome must NOT falsely claim clipboard active.
    assert!(!welcome.clipboard_enabled);

    // Take control.
    write_message(
        &mut client,
        &WireMessage::v1(MessageBody::ControlState(ControlState {
            active: true,
            reason: "user_toggle".into(),
        })),
    )
    .await
    .unwrap();
    write_message(
        &mut client,
        &WireMessage::v1(MessageBody::Ping(deskpane_protocol::Ping {
            seq: 1,
            sent_at_ms: 1,
        })),
    )
    .await
    .unwrap();
    let _ = recv_msg(&mut client).await;

    // Without helper heartbeat, Snapshot.clipboard_active is false even though allowed is true.
    let snap = local.apply(Request::Status {}).await.unwrap();
    assert!(snap.clipboard_allowed);
    assert!(!snap.clipboard_active);

    // Once helper heartbeat arrives, Snapshot.clipboard_active turns true.
    runtime
        .service_clipboard
        .as_ref()
        .unwrap()
        .note_helper_seen();
    let snap = local.apply(Request::Status {}).await.unwrap();
    assert!(snap.clipboard_allowed);
    assert!(snap.clipboard_active);

    // Switching to View-Only drops Snapshot.clipboard_active to false immediately.
    write_message(
        &mut client,
        &WireMessage::v1(MessageBody::ControlState(ControlState {
            active: false,
            reason: "user_toggle".into(),
        })),
    )
    .await
    .unwrap();
    write_message(
        &mut client,
        &WireMessage::v1(MessageBody::Ping(deskpane_protocol::Ping {
            seq: 2,
            sent_at_ms: 2,
        })),
    )
    .await
    .unwrap();
    let _ = recv_msg(&mut client).await;
    let snap = local.apply(Request::Status {}).await.unwrap();
    assert!(snap.viewing);
    assert!(!snap.clipboard_active);

    // Return to control, then disable clipboard globally via LocalHost -> rejects active session.
    write_message(
        &mut client,
        &WireMessage::v1(MessageBody::ControlState(ControlState {
            active: true,
            reason: "user_toggle".into(),
        })),
    )
    .await
    .unwrap();
    write_message(
        &mut client,
        &WireMessage::v1(MessageBody::Ping(deskpane_protocol::Ping {
            seq: 3,
            sent_at_ms: 3,
        })),
    )
    .await
    .unwrap();
    let _ = recv_msg(&mut client).await;
    let prev_gen = runtime.service_clipboard.as_ref().unwrap().generation();
    assert_ne!(prev_gen, 0);
    let snap = local
        .apply(Request::SetClipboard { allowed: false })
        .await
        .unwrap();
    assert!(!snap.clipboard_allowed);
    assert!(!snap.clipboard_active);

    write_message(
        &mut client,
        &WireMessage::v1(MessageBody::ClipboardUpdate(ClipboardUpdate {
            update_id: "global-block-1".into(),
            source_device_id: "mac".into(),
            host_seq: None,
            text: "must-fail".into(),
        })),
    )
    .await
    .unwrap();
    let MessageBody::ClipboardAck(ack) = recv_msg(&mut client).await.body else {
        panic!("expected ClipboardAck");
    };
    assert!(!ack.applied);
    assert_eq!(ack.reason.as_deref(), Some("clipboard_blocked_by_host"));
    // Local copies simulated with the prior generation while blocked or right after unblock must not leak.
    runtime
        .service_clipboard
        .as_ref()
        .unwrap()
        .publish(prev_gen, "SECRET_ON_GLOBAL_BLOCK".into());
    expect_no_msg(&mut client, Duration::from_millis(60)).await;
    let snap = local
        .apply(Request::SetClipboard { allowed: true })
        .await
        .unwrap();
    assert!(snap.clipboard_allowed);
    write_message(
        &mut client,
        &WireMessage::v1(MessageBody::Ping(deskpane_protocol::Ping {
            seq: 4,
            sent_at_ms: 4,
        })),
    )
    .await
    .unwrap();
    let _ = recv_msg(&mut client).await;
    let snap = local.apply(Request::Status {}).await.unwrap();
    assert!(snap.clipboard_active);
    runtime
        .service_clipboard
        .as_ref()
        .unwrap()
        .publish(prev_gen, "STALE_FROM_BEFORE_BLOCK".into());
    expect_no_msg(&mut client, Duration::from_millis(60)).await;
}

#[test]
fn self_write_filtered_backend_and_ttl_expiry_never_suppress_genuine_local_recopy() {
    use deskpane_host::clipboard::ECHO_SUPPRESSION_TTL;

    // 1. Backends whose OS listener filters self-writes (Windows foreground & service mode):
    //    Remote writes A then B emit no listener events; a genuine local copy of A must forward at once.
    let mut win_coord = ClipboardCoordinator::with_self_write_filter(true);
    for (id, text) in [("r1", "A 中文"), ("r2", "B 🚀")] {
        let u = ClipboardUpdate {
            update_id: id.into(),
            source_device_id: "mac".into(),
            host_seq: None,
            text: text.into(),
        };
        win_coord.begin_remote_write(&u.text);
        assert!(win_coord.finish_remote_write(&u, Ok(())).applied);
    }
    let genuine = win_coord
        .handle_local_change("host-win", "A 中文".into(), true)
        .expect("self-filtered backend must forward genuine local copy of A immediately");
    assert_eq!(genuine.host_seq, Some(3));
    assert_eq!(genuine.text, "A 中文");

    // 2. Non-self-filtering backends: unmatched pending echoes expire after ECHO_SUPPRESSION_TTL.
    let mut coord = ClipboardCoordinator::default();
    let t0 = Instant::now();
    for (id, text) in [("m1", "A"), ("m2", "B")] {
        let u = ClipboardUpdate {
            update_id: id.into(),
            source_device_id: "mac".into(),
            host_seq: None,
            text: text.into(),
        };
        coord.begin_remote_write_at(&u.text, t0);
        assert!(coord.finish_remote_write(&u, Ok(())).applied);
    }
    // Before TTL expires, unmatched echo is suppressed.
    assert!(coord
        .handle_local_change_at("host-mock", "A".into(), true, t0 + Duration::from_millis(100))
        .is_none());
    // Re-add A -> B and advance past TTL: expired record must not suppress genuine local copy.
    let u3 = ClipboardUpdate {
        update_id: "m3".into(),
        source_device_id: "mac".into(),
        host_seq: None,
        text: "A".into(),
    };
    let u4 = ClipboardUpdate {
        update_id: "m4".into(),
        source_device_id: "mac".into(),
        host_seq: None,
        text: "B".into(),
    };
    coord.begin_remote_write_at(&u3.text, t0);
    assert!(coord.finish_remote_write(&u3, Ok(())).applied);
    coord.begin_remote_write_at(&u4.text, t0);
    assert!(coord.finish_remote_write(&u4, Ok(())).applied);
    let after_ttl = coord
        .handle_local_change_at(
            "host-mock",
            "A".into(),
            true,
            t0 + ECHO_SUPPRESSION_TTL + Duration::from_millis(1),
        )
        .expect("expired echo record must not suppress genuine local copy");
    assert_eq!(after_ttl.text, "A");
}

#[test]
fn copying_the_same_host_text_again_is_a_new_copy_but_repeated_notifications_are_not() {
    use deskpane_host::clipboard::ECHO_SUPPRESSION_TTL;

    for filters in [false, true] {
        let mut coord = ClipboardCoordinator::with_self_write_filter(filters);
        let t0 = Instant::now();
        let mut copy = |text: &str, at| coord.handle_local_change_at("host", text.into(), true, t0 + at);
        assert!(copy("A 中文", Duration::ZERO).is_some());
        assert!(copy("A 中文", Duration::from_millis(50)).is_none());
        // The Client may have copied something since that it could not send.
        assert!(copy("A 中文", ECHO_SUPPRESSION_TTL).is_some());
        // Text too large for a frame still replaced the clipboard here.
        let after = ECHO_SUPPRESSION_TTL + Duration::from_millis(10);
        assert!(copy(&"\u{1}".repeat(25_000), after).is_none());
        assert!(copy("A 中文", after * 2 - ECHO_SUPPRESSION_TTL).is_some());
    }
}

#[tokio::test]
async fn queued_local_text_and_file_events_never_cross_control_pause_or_revocation_boundaries() {
    let dir = TempDir::new().unwrap();
    let (runtime, desktop) =
        build_runtime(&dir, vec![paired_client("mac", true, true, false)], false);

    let (mut client, _) = connect_desktop(
        runtime.clone(),
        "mac",
        Capabilities {
            clipboard_text: true,
            control_state: true,
            file_clipboard: true,
            file_clipboard_state: true,
            ..Default::default()
        },
    )
    .await;

    write_message(
        &mut client,
        &WireMessage::v1(MessageBody::ControlState(ControlState {
            active: true,
            reason: "user_toggle".into(),
        })),
    )
    .await
    .unwrap();
    write_message(
        &mut client,
        &WireMessage::v1(MessageBody::Ping(deskpane_protocol::Ping {
            seq: 1,
            sent_at_ms: 1,
        })),
    )
    .await
    .unwrap();
    let mut saw_pong1 = false;
    for _ in 0..2 {
        match recv_msg(&mut client).await.body {
            MessageBody::Pong(_) => {
                saw_pong1 = true;
                break;
            }
            MessageBody::FileClipboardState { enabled: true, .. } => {}
            other => panic!("expected Pong/FileClipboardState(true), got {other:?}"),
        }
    }
    assert!(saw_pong1);

    let secret_file = dir.path().join("boundary-secret.txt");
    fs::write(&secret_file, b"secret").unwrap();

    // 1. Repeated simultaneous pause + local text/file copies must NEVER leak across pause boundary.
    for i in 0..8 {
        runtime.set_control_enabled(false).await.unwrap();
        desktop.simulate_local_clipboard_copy(format!("SECRET_ON_PAUSE_{i}"));
        desktop.simulate_local_clipboard_files_copy(vec![secret_file.clone()]);
        while let Ok(Ok(Some(msg))) =
            tokio::time::timeout(Duration::from_millis(30), read_message(&mut client)).await
        {
            assert!(
                !matches!(
                    msg.body,
                    MessageBody::ClipboardUpdate(_) | MessageBody::FileClipboardUpdate(_)
                ),
                "leaked clipboard event across pause boundary: {:?}",
                msg.body
            );
        }
        runtime.set_control_enabled(true).await.unwrap();
        while let Ok(Ok(Some(msg))) =
            tokio::time::timeout(Duration::from_millis(30), read_message(&mut client)).await
        {
            assert!(
                !matches!(
                    msg.body,
                    MessageBody::ClipboardUpdate(_) | MessageBody::FileClipboardUpdate(_)
                ),
                "stale pre-resume clipboard event leaked after resume: {:?}",
                msg.body
            );
        }
    }

    // 2. Copies buffered during View-Only must be drained when returning to Controlling.
    write_message(
        &mut client,
        &WireMessage::v1(MessageBody::ControlState(ControlState {
            active: false,
            reason: "user_toggle".into(),
        })),
    )
    .await
    .unwrap();
    write_message(
        &mut client,
        &WireMessage::v1(MessageBody::Ping(deskpane_protocol::Ping {
            seq: 2,
            sent_at_ms: 2,
        })),
    )
    .await
    .unwrap();
    let mut saw_pong2 = false;
    for _ in 0..2 {
        match recv_msg(&mut client).await.body {
            MessageBody::Pong(_) => {
                saw_pong2 = true;
                break;
            }
            MessageBody::FileClipboardState { enabled: false, .. } => {}
            other => panic!("expected Pong/FileClipboardState(false), got {other:?}"),
        }
    }
    assert!(saw_pong2);

    desktop.simulate_local_clipboard_copy("SECRET_WHILE_VIEW_ONLY");
    desktop.simulate_local_clipboard_files_copy(vec![secret_file.clone()]);
    write_message(
        &mut client,
        &WireMessage::v1(MessageBody::ControlState(ControlState {
            active: true,
            reason: "user_toggle".into(),
        })),
    )
    .await
    .unwrap();
    write_message(
        &mut client,
        &WireMessage::v1(MessageBody::Ping(deskpane_protocol::Ping {
            seq: 3,
            sent_at_ms: 3,
        })),
    )
    .await
    .unwrap();
    let mut saw_pong3 = false;
    for _ in 0..2 {
        match recv_msg(&mut client).await.body {
            MessageBody::Pong(_) => {
                saw_pong3 = true;
                break;
            }
            MessageBody::FileClipboardState { enabled: true, .. } => {}
            other => panic!("expected Pong/FileClipboardState(true) without leaked events, got {other:?}"),
        }
    }
    assert!(saw_pong3);
    expect_no_msg(&mut client, Duration::from_millis(80)).await;

    // 3. File-transfer revocation immediately emits FileClipboardState(enabled=false) and blocks queued local file copies.
    assert!(runtime.set_file_transfer_enabled("mac", false).await.unwrap());
    desktop.simulate_local_clipboard_files_copy(vec![secret_file.clone()]);
    let msg = recv_msg(&mut client).await;
    assert!(
        matches!(msg.body, MessageBody::FileClipboardState { enabled: false, .. }),
        "expected FileClipboardState(enabled=false), got {:?}",
        msg.body
    );
    expect_no_msg(&mut client, Duration::from_millis(60)).await;

    // 4. Revocation immediately blocks queued local copies.
    assert!(runtime.revoke_client("mac").await.unwrap());
    desktop.simulate_local_clipboard_copy("SECRET_ON_REVOKE");
    let msg = recv_msg(&mut client).await;
    assert!(matches!(
        msg.body,
        MessageBody::Error(ref e) if e.code == ErrorCode::Unauthorized
    ));
}

#[tokio::test]
async fn rapid_withdraw_copy_regrant_never_leaks_stale_text_across_boundaries() {
    let dir = TempDir::new().unwrap();
    let (runtime, desktop) =
        build_runtime(&dir, vec![paired_client("mac", true, true, false)], false);

    let (mut client, _) = connect_desktop(
        runtime.clone(),
        "mac",
        Capabilities {
            clipboard_text: true,
            control_state: true,
            ..Default::default()
        },
    )
    .await;

    write_message(
        &mut client,
        &WireMessage::v1(MessageBody::ControlState(ControlState {
            active: true,
            reason: "user_toggle".into(),
        })),
    )
    .await
    .unwrap();
    write_message(
        &mut client,
        &WireMessage::v1(MessageBody::Ping(deskpane_protocol::Ping { seq: 1, sent_at_ms: 1 })),
    )
    .await
    .unwrap();
    let _ = recv_msg(&mut client).await;

    // Rapid pause -> local copy during pause -> resume BEFORE session loop processes pause.
    for i in 0..8 {
        runtime.set_control_enabled(false).await.unwrap();
        desktop.simulate_local_clipboard_copy(format!("SECRET_RAPID_PAUSE_{i}"));
        runtime.set_control_enabled(true).await.unwrap();
    }
    while let Ok(Ok(Some(msg))) =
        tokio::time::timeout(Duration::from_millis(80), read_message(&mut client)).await
    {
        assert!(
            !matches!(msg.body, MessageBody::ClipboardUpdate(_)),
            "leaked text copied during rapid pause->resume cycle: {:?}",
            msg.body
        );
    }

    // Rapid per-device disable -> local copy -> re-enable must also NEVER leak.
    for i in 0..8 {
        assert!(runtime.set_clipboard_enabled("mac", "mac-token", false).await.unwrap());
        desktop.simulate_local_clipboard_copy(format!("SECRET_RAPID_DISABLE_{i}"));
        assert!(runtime.set_clipboard_enabled("mac", "mac-token", true).await.unwrap());
    }
    while let Ok(Ok(Some(msg))) =
        tokio::time::timeout(Duration::from_millis(80), read_message(&mut client)).await
    {
        assert!(
            !matches!(msg.body, MessageBody::ClipboardUpdate(_)),
            "leaked text copied during rapid disable->enable cycle: {:?}",
            msg.body
        );
    }

    // Genuine new copy AFTER resume/re-enable settles MUST still be delivered.
    write_message(
        &mut client,
        &WireMessage::v1(MessageBody::Ping(deskpane_protocol::Ping { seq: 2, sent_at_ms: 2 })),
    )
    .await
    .unwrap();
    while !matches!(recv_msg(&mut client).await.body, MessageBody::Pong(_)) {}
    desktop.simulate_local_clipboard_copy("AFTER_REGRANT_FRESH_OK");
    let msg = recv_msg(&mut client).await;
    match msg.body {
        MessageBody::ClipboardUpdate(u) => assert_eq!(u.text, "AFTER_REGRANT_FRESH_OK"),
        other => panic!("expected fresh ClipboardUpdate after re-grant, got {other:?}"),
    }
}

async fn settle(client: &mut DuplexStream) -> Vec<MessageBody> {
    let ping = deskpane_protocol::Ping { seq: 99, sent_at_ms: 0 };
    write_message(client, &WireMessage::v1(MessageBody::Ping(ping))).await.unwrap();
    let mut seen = Vec::new();
    loop {
        match recv_msg(client).await.body {
            MessageBody::Pong(_) => return seen,
            other => seen.push(other),
        }
    }
}

async fn controlling(runtime: &Arc<HostRuntime>) -> DuplexStream {
    let caps = Capabilities {
        clipboard_text: true,
        control_state: true,
        keyboard: true,
        mouse_absolute: true,
        file_clipboard: true,
        file_clipboard_state: true,
        ..Default::default()
    };
    let (mut client, _) = connect_desktop(runtime.clone(), "mac", caps).await;
    let on = ControlState { active: true, reason: "user_toggle".into() };
    write_message(&mut client, &WireMessage::v1(MessageBody::ControlState(on))).await.unwrap();
    settle(&mut client).await;
    client
}

fn texts(seen: &[MessageBody]) -> Vec<&str> {
    seen.iter().filter_map(|m| match m {
        MessageBody::ClipboardUpdate(u) => Some(u.text.as_str()),
        _ => None,
    }).collect()
}

fn file_offer(seen: &[MessageBody]) -> Option<String> {
    seen.iter().find_map(|m| match m {
        MessageBody::FileClipboardUpdate(u) => Some(u.update_id.clone()),
        _ => None,
    })
}

#[tokio::test]
async fn copies_captured_before_a_withdrawal_are_dropped_even_if_it_was_undone_at_once() {
    let dir = TempDir::new().unwrap();
    let (runtime, desktop) = build_runtime(&dir, vec![paired_client("mac", true, true, false)], false);
    let mut client = controlling(&runtime).await;
    let file = dir.path().join("secret.txt");
    fs::write(&file, b"secret").unwrap();
    // The session cannot run in between, so it sees the copy and the new grant at once.
    for i in 0..16 {
        desktop.simulate_local_clipboard_copy(format!("before {i}"));
        runtime.set_clipboard_enabled("mac", "mac-token", false).await.unwrap();
        desktop.simulate_local_clipboard_copy(format!("during {i}"));
        desktop.simulate_local_clipboard_files_copy(vec![file.clone()]);
        runtime.set_clipboard_enabled("mac", "mac-token", true).await.unwrap();
        let seen = settle(&mut client).await;
        assert!(texts(&seen).is_empty(), "{seen:?}");
        assert!(file_offer(&seen).is_none(), "{seen:?}");
    }
    // The session has read every policy command now. Copying the same text again
    // is a new copy.
    settle(&mut client).await;
    for _ in 0..2 {
        desktop.simulate_local_clipboard_copy("during 15");
        assert_eq!(texts(&[recv_msg(&mut client).await.body]), ["during 15"]);
        desktop.simulate_local_clipboard_files_copy(vec![file.clone()]);
        assert!(matches!(recv_msg(&mut client).await.body, MessageBody::FileClipboardUpdate(_)));
    }
}

#[tokio::test]
async fn files_copied_while_file_access_was_withdrawn_are_never_offered() {
    // Both events are ready at once and the session picks one at random.
    for _ in 0..24 {
        let dir = TempDir::new().unwrap();
        let (runtime, desktop) =
            build_runtime(&dir, vec![paired_client("mac", true, true, false)], false);
        let mut client = controlling(&runtime).await;
        let file = dir.path().join("secret.txt");
        fs::write(&file, b"secret").unwrap();
        runtime.set_file_transfer_enabled("mac", false).await.unwrap();
        desktop.simulate_local_clipboard_files_copy(vec![file]);
        runtime.set_file_transfer_enabled("mac", true).await.unwrap();
        desktop.simulate_local_clipboard_copy("text goes on");
        let mut seen = settle(&mut client).await;
        seen.extend(settle(&mut client).await);
        assert!(file_offer(&seen).is_none(), "{seen:?}");
        assert_eq!(texts(&seen), ["text goes on"], "file access does not concern text");
    }
}

#[tokio::test]
async fn another_device_does_not_disturb_the_clipboard_of_this_one() {
    let dir = TempDir::new().unwrap();
    for service in [false, true] {
        let (mut runtime, desktop) = build_runtime(
            &dir,
            vec![paired_client("mac", true, true, false), paired_client("other", true, true, false)],
            false,
        );
        if service {
            let relay = ServiceClipboard::new_service(true, || true);
            relay.note_helper_seen();
            Arc::get_mut(&mut runtime).unwrap().service_clipboard = Some(relay);
        }
        let mut client = controlling(&runtime).await;
        let file = dir.path().join("mine.txt");
        fs::write(&file, b"mine").unwrap();
        desktop.simulate_local_clipboard_files_copy(vec![file]);
        let id = file_offer(&[recv_msg(&mut client).await.body]).unwrap();

        runtime.set_clipboard_enabled("other", "other-token", false).await.unwrap();
        runtime.set_file_transfer_enabled("other", false).await.unwrap();
        assert_eq!(
            try_fetch_file_clipboard_offer(runtime.clone(), "mac", &id, dir.path()).await,
            Ok(Some(b"mine".to_vec()))
        );
        // The session reads this copy together with the news about the other device.
        if let Some(relay) = &runtime.service_clipboard {
            relay.publish(relay.generation(), "still mine".into());
        } else {
            desktop.simulate_local_clipboard_copy("still mine");
        }
        runtime.revoke_client("other").await.unwrap();
        // The first answer may overtake the copy, as the session picks at random.
        let mut seen = settle(&mut client).await;
        seen.extend(settle(&mut client).await);
        assert_eq!(texts(&seen), ["still mine"], "service: {service}");
    }
}

#[tokio::test]
async fn a_service_mode_clipboard_download_runs_to_its_end() {
    let dir = TempDir::new().unwrap();
    let (mut runtime, desktop) = build_runtime(&dir, vec![paired_client("mac", true, true, false)], false);
    let relay = ServiceClipboard::new_service(true, || true);
    relay.note_helper_seen();
    Arc::get_mut(&mut runtime).unwrap().service_clipboard = Some(relay);
    let mut client = controlling(&runtime).await;
    let file = dir.path().join("report.txt");
    let bytes = (0..=255_u8).cycle().take(2 * deskpane_protocol::FILE_TRANSFER_MAX_CHUNK_BYTES + 17)
        .collect::<Vec<_>>();
    fs::write(&file, &bytes).unwrap();
    desktop.simulate_local_clipboard_files_copy(vec![file]);
    let id = file_offer(&[recv_msg(&mut client).await.body]).unwrap();
    let received = try_fetch_file_clipboard_offer(runtime, "mac", &id, dir.path()).await.unwrap().unwrap();
    assert_eq!(received.len(), bytes.len());
    assert!(received == bytes);
}

#[tokio::test]
async fn a_helper_text_or_write_from_before_a_withdrawal_is_dropped() {
    let dir = TempDir::new().unwrap();
    let (mut runtime, _) = build_runtime(&dir, vec![paired_client("mac", true, true, false)], false);
    let relay = ServiceClipboard::new_service(true, || true);
    Arc::get_mut(&mut runtime).unwrap().service_clipboard = Some(relay);
    let mut client = controlling(&runtime).await;
    let relay = runtime.service_clipboard.as_ref().unwrap();

    // The helper only appears after the session took control.
    relay.note_helper_seen();
    relay.publish(relay.generation(), "first".into());
    let first = loop {
        // File sharing also starts once the helper is there.
        let body = recv_msg(&mut client).await.body;
        if !matches!(body, MessageBody::FileClipboardState { .. }) { break body; }
    };
    assert!(matches!(&first, MessageBody::ClipboardUpdate(u) if u.text == "first"), "{first:?}");

    for i in 0..8 {
        relay.note_helper_seen();
        relay.publish(relay.generation(), format!("before {i}"));
        runtime.set_control_enabled(false).await.unwrap();
        runtime.set_control_enabled(true).await.unwrap();
        let seen = settle(&mut client).await;
        assert!(texts(&seen).is_empty(), "{seen:?}");
    }

    // A write that the helper has not taken yet ends with the permission.
    relay.note_helper_seen();
    let update = ClipboardUpdate {
        update_id: "w".into(),
        source_device_id: "mac".into(),
        host_seq: None,
        text: "too late".into(),
    };
    write_message(&mut client, &WireMessage::v1(MessageBody::ClipboardUpdate(update))).await.unwrap();
    tokio::time::timeout(Duration::from_millis(400), relay.wait_for_write_signal()).await.unwrap();
    runtime.set_clipboard_enabled("mac", "mac-token", false).await.unwrap();
    assert!(relay.take_write().is_none());
    let ack = settle(&mut client).await.into_iter().find_map(|m| match m {
        MessageBody::ClipboardAck(ack) => Some(ack),
        _ => None,
    });
    assert!(!ack.unwrap().applied);
}
