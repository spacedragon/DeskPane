use std::{fs, sync::Arc, time::Duration};

use crate::model::{
    clipboard::ClipboardLease, clipboard_owner::ClipboardOwner,
    file_clipboard::FileClipboardController, state::TransportKind, store::PairedHostRecord,
};
use crate::transport::{
    BoxFuture, ConnectedTransport, HostClientEvent, HostSessionClient, HostTransport,
    TransportError, TransportTarget,
};
use deskpane_host::{
    config::{HostStore, PairedClient},
    desktop::mock::MockDesktopBackend,
    service_clipboard::ServiceClipboard,
    session::{HostRuntime, handle_connection},
};
use deskpane_protocol::{MessageBody, WireMessage, read_message, write_message};
use tokio::io::duplex;

struct Loopback(async_channel::Sender<MessageBody>, Arc<HostRuntime>);

impl HostTransport for Loopback {
    fn name(&self) -> &'static str {
        "loopback"
    }

    fn connect<'a>(
        &'a self,
        _: &'a TransportTarget,
    ) -> BoxFuture<'a, Result<ConnectedTransport, TransportError>> {
        Box::pin(async move {
            let (client, mut tap) = duplex(256 * 1024);
            let (mut forward, server) = duplex(256 * 1024);
            let runtime = self.1.clone();
            let tx = self.0.clone();
            crate::transport::client::host_runtime().spawn(async move { handle_connection(server, runtime).await });
            tokio::spawn(async move {
                let (mut reader, mut writer) = tokio::io::split(&mut tap);
                let (mut back, mut host) = tokio::io::split(&mut forward);
                tokio::select! {
                    _ = tokio::io::copy(&mut back, &mut writer) => {}
                    _ = async {
                        while let Ok(Some(msg)) = read_message(&mut reader).await {
                            let _ = tx.send(msg.body.clone()).await;
                            if write_message(&mut host, &msg).await.is_err() { break; }
                        }
                    } => {}
                }
            });
            Ok(ConnectedTransport {
                stream: Box::new(client),
                transport_kind: TransportKind::Lan,
                peer_fingerprint: "test".into(),
                endpoint: None,
                iroh_connection: None,
            })
        })
    }
}

#[tokio::test]
async fn file_clipboard_wire() {
    #[cfg(target_os = "macos")]
    crate::bridge::NativeBridge::isolate_test_process();
    tokio::time::timeout(Duration::from_secs(10), exercise(false))
        .await
        .unwrap();
}

fn control(active: bool) -> WireMessage {
    WireMessage::v1(MessageBody::ControlState(deskpane_protocol::ControlState {
        text_control_epoch: None,
        active,
        reason: "user_toggle".into(),
    }))
}

#[tokio::test]
async fn service_gate_disconnect_revokes_the_grant() {
    #[cfg(target_os = "macos")]
    crate::bridge::NativeBridge::isolate_test_process();
    tokio::time::timeout(Duration::from_secs(10), exercise(true))
        .await
        .unwrap();
}

async fn exercise(managed: bool) {
    let root = tempfile::tempdir().unwrap();
    let store = HostStore::new(root.path()).unwrap();
    let mut state = store.load_state().unwrap();
    state.paired_clients.push(PairedClient {
        kind: Default::default(),
        client_id: "fixture".into(),
        client_name: "fixture".into(),
        auth_token: "test".into(),
        clipboard_enabled: true,
        file_transfer_enabled: true,
        gamepad_enabled: false,
        gamepad_revision: 0,
        terminal_enabled: false,
        paired_at_unix: 1,
    });
    store.save_state(&state).unwrap();
    let desktop = Arc::new(MockDesktopBackend::default());
    let mut runtime = HostRuntime::new(store, state, desktop.clone(), None);
    runtime.file_transfer_root = Some(root.path().to_owned());
    runtime.service_clipboard = Some(ServiceClipboard::new(false, || true));
    if managed {
        runtime.service_gate = Some(tokio::sync::watch::channel(true).0);
    }
    let runtime = Arc::new(runtime);
    let (tx, wire) = async_channel::unbounded();
    let (client, events) = HostSessionClient::new(Arc::new(Loopback(tx, runtime.clone())));
    let record = PairedHostRecord {
        host_id: "example".into(),
        host_name: "example".into(),
        address: "loopback".into(),
        port: 1,
        cert_fingerprint: "test".into(),
        auth_token: "test".into(),
        clipboard_enabled: true,
        selected_display_id: None,
        client_id: None,
        wake_interfaces: Vec::new(),
        power_capable: None,
    };
    client.connect(record.clone(), "fixture".into(), "fixture".into());
    let mut clip = FileClipboardController::new("fixture".into(), 0);
    let file = root.path().join("synthetic.txt");
    fs::write(&file, b"sample").unwrap();
    let welcome = loop {
        match tokio::time::timeout(Duration::from_secs(3), events.recv())
            .await
            .unwrap()
            .unwrap()
        {
            HostClientEvent::Connected { welcome, .. } => break welcome,
            HostClientEvent::Disconnected { reason, .. } => panic!("{reason}"),
            _ => {}
        }
    };
    assert!(!welcome.clipboard_enabled && welcome.capabilities.file_clipboard);
    assert!(welcome.capabilities.file_clipboard_state);
    let MessageBody::Hello(hello) = wire.recv().await.unwrap() else {
        panic!("missing hello")
    };
    // A Host predating file_clipboard_state ignores it and sees no opt-in.
    assert!(!hello.capabilities.file_clipboard && hello.capabilities.file_clipboard_state);
    let toggle = |enabled| {
        WireMessage::v1(MessageBody::ClipboardToggle(
            deskpane_protocol::ClipboardToggle { enabled },
        ))
    };
    let next_state = async |allowed| {
        loop {
            match events.recv().await.unwrap() {
                HostClientEvent::FileClipboardState(_, grant) if grant.is_some() == allowed => {
                    return grant;
                }
                HostClientEvent::FileClipboardUpdate(..) => panic!("unexpected remote offer"),
                HostClientEvent::Disconnected { reason, .. } => panic!("{reason}"),
                _ => {}
            }
        }
    };
    // GPUI restores a saved-on preference even when Welcome says off.
    client.send(toggle(true));
    client.send(control(true));
    next_state(false).await;
    next_state(false).await;
    assert!(
        clip.poll_local_files(1, || panic!("read while disabled"))
            .is_none()
    );
    assert!(clip.local_offer_paths.is_empty());

    // The file workspace remains usable with the relay off.
    let (files, transfers) = crate::transport::FileTransferConnection::new(
        record.clone(),
        "fixture".into(),
        "fixture".into(),
        client.transport(),
        Default::default(),
    );
    files.connect(None);
    while !matches!(
        transfers.recv().await.unwrap().event,
        crate::transport::FileTransferClientEvent::Ready(_)
    ) {}

    let upload = tempfile::tempdir().unwrap();
    let manual = upload.path().join("manual.txt");
    fs::write(&manual, b"manual").unwrap();
    assert!(files.send(crate::transport::FileTransferCommand::Upload {
        transfer_id: "ordinary".into(),
        local_sources: vec![manual],
        remote_dest_dir: root.path().to_string_lossy().into_owned(),
        conflict_policy: deskpane_protocol::ConflictPolicy::KeepBoth,
        resume_token: None,
    }));
    loop {
        if let crate::transport::FileTransferClientEvent::TransferCompleted { success, .. } =
            transfers.recv().await.unwrap().event
        {
            assert!(success);
            break;
        }
    }
    assert_eq!(fs::read(root.path().join("manual.txt")).unwrap(), b"manual");
    let mut starts = 0;
    while let Ok(body) = wire.try_recv() {
        match body {
            MessageBody::FileTransferStart(start) => {
                assert_eq!(start.transfer_id, "ordinary");
                assert_eq!(start.entries[0].relative_path, "manual.txt");
                starts += 1;
            }
            MessageBody::FileClipboardUpdate(_) => panic!("clipboard offer during manual upload"),
            _ => {}
        }
    }
    assert_eq!(starts, 1);

    let relay = runtime.service_clipboard.as_ref().unwrap();
    relay.allow(true);
    let grant = next_state(true).await.unwrap();
    clip.confirm(grant.clone(), 1);
    assert!(
        clip.poll_local_files(1, || panic!("dumped existing copy"))
            .is_none()
    );
    assert!(
        !std::iter::from_fn(|| wire.try_recv().ok()).any(|m| matches!(
            m,
            MessageBody::FileClipboardUpdate(_) | MessageBody::FileTransferStart(_)
        ))
    );
    let msg = clip
        .poll_local_files(2, || Some(vec![file.clone()]))
        .unwrap();
    client.send_file_clipboard(&grant, msg.clone());
    loop {
        if let MessageBody::FileClipboardUpdate(update) = wire.recv().await.unwrap() {
            assert_eq!(update.items[0].name, "synthetic.txt");
            assert_eq!(update.total_bytes, 6);
            break;
        }
    }
    loop {
        if let HostClientEvent::FileClipboardAck(_, ack) = events.recv().await.unwrap() {
            assert!(ack.applied);
            break;
        }
    }
    if managed {
        // A real managed Windows desktop has no native file subscription.
        // Exercise only client-to-Host and cancellation on the service gate.
        runtime.set_control_enabled(false).await.unwrap();
        while !matches!(
            events.recv().await.unwrap(),
            HostClientEvent::Disconnected { .. }
        ) {}
        let mut grant = grant;
        assert!(grant.signal.changed().await.is_err());
        assert!(!clip.is_authorized());
        return;
    }
    desktop.simulate_local_clipboard_files_copy(vec![file.clone()]);
    loop {
        if let HostClientEvent::FileClipboardUpdate(_, _, offer) = events.recv().await.unwrap() {
            assert_eq!(offer.items[0].name, "synthetic.txt");
            assert!(clip.handle_remote_update(&offer).is_some());
            break;
        }
    }
    // Explicit clipboard sends use a second file connection. Revoking
    // while it is ready must close it before a delayed upload can start.
    let (pending, pending_events) = crate::transport::FileTransferConnection::new(
        record.clone(),
        "fixture".into(),
        "fixture".into(),
        client.transport(),
        Default::default(),
    );
    let mut lease = ClipboardLease::default();
    lease.update(true, true);
    let mut owner = ClipboardOwner::new(Some(root.path().join("clipboard-owner")));
    drop(owner.check(|| true, None, true));
    let upload = clip.begin_upload(&lease, owner.claim().unwrap(), 2).unwrap();
    assert_eq!(upload.sources, [file.clone()]);
    pending.connect_clipboard(upload.basis);
    while !matches!(
        pending_events.recv().await.unwrap().event,
        crate::transport::FileTransferClientEvent::Ready(_)
    ) {}
    // A replacement generation invalidates both directions even if still allowed.
    relay.allow(false);
    relay.allow(true);
    let fresh = next_state(true).await.unwrap();
    assert!(!clip.is_authorized());
    while !matches!(
        pending_events.recv().await.unwrap().event,
        crate::transport::FileTransferClientEvent::Disconnected { .. }
    ) {}
    assert!(
        !pending.send(crate::transport::FileTransferCommand::Upload {
            transfer_id: "late".into(),
            local_sources: vec![file.clone()],
            remote_dest_dir: root.path().to_string_lossy().into_owned(),
            conflict_policy: deskpane_protocol::ConflictPolicy::KeepBoth,
            resume_token: None,
        })
    );
    clip.confirm(fresh.clone(), 3);
    assert!(clip.remote_offer.is_none() && clip.local_offer_paths.is_empty());
    assert!(clip.poll_local_files(3, || panic!()).is_none());
    client.send_file_clipboard(&grant, msg.clone());

    client.send(control(false));
    assert!(!clip.is_authorized());
    next_state(false).await;
    desktop.simulate_local_clipboard_files_copy(vec![file.clone()]);
    client.send(control(true));
    let active = next_state(true).await.unwrap();
    runtime.set_control_enabled(false).await.unwrap();
    next_state(false).await;
    assert!(active.has_changed().is_err());
    runtime.set_control_enabled(true).await.unwrap();
    let resumed = next_state(true).await.unwrap();
    relay.allow(false);
    next_state(false).await;
    client.send_file_clipboard(&resumed, msg.clone());
    assert!(resumed.has_changed().is_err());
    relay.allow(true);
    let renewed = next_state(true).await.unwrap();
    client.send(toggle(false));
    client.send(toggle(true));
    assert!(renewed.has_changed().is_err());
    let renewed = next_state(true).await.unwrap();
    runtime
        .set_file_transfer_enabled("fixture", false)
        .await
        .unwrap();
    runtime
        .set_file_transfer_enabled("fixture", true)
        .await
        .unwrap();
    next_state(false).await;
    assert!(renewed.has_changed().is_err());
    client.send(control(true));
    next_state(false).await;
    client.disconnect();
    assert!(
        !std::iter::from_fn(|| wire.try_recv().ok()).any(|m| matches!(
            m,
            MessageBody::FileClipboardUpdate(_) | MessageBody::FileTransferStart(_)
        ))
    );
}

#[tokio::test]
async fn no_clipboard_capability_without_a_local_clipboard() {
    let root = tempfile::tempdir().unwrap();
    let store = HostStore::new(root.path()).unwrap();
    let state = store.load_state().unwrap();
    let desktop = Arc::new(MockDesktopBackend::default());
    let runtime = Arc::new(HostRuntime::new(store, state, desktop, None));
    for supported in [false, true] {
        let (tx, wire) = async_channel::unbounded();
        let (client, _events) = HostSessionClient::new(Arc::new(Loopback(tx, runtime.clone())));
        client.set_local_clipboard(supported);
        let record = PairedHostRecord {
            host_id: "example".into(),
            host_name: "example".into(),
            address: "loopback".into(),
            port: 1,
            cert_fingerprint: "test".into(),
            auth_token: "test".into(),
            clipboard_enabled: true,
            selected_display_id: None,
            client_id: None,
            wake_interfaces: Vec::new(),
            power_capable: None,
        };
        client.connect(record, "fixture".into(), "fixture".into());
        let hello = tokio::time::timeout(Duration::from_secs(5), wire.recv()).await.unwrap();
        let Ok(MessageBody::Hello(hello)) = hello else { panic!("missing hello") };
        let caps = hello.capabilities;
        assert_eq!((caps.clipboard_text, caps.file_clipboard_state), (supported, supported));
        assert_eq!(caps.clipboard_policy, supported.then_some(0));
        assert!(!caps.clipboard_image && caps.keyboard && caps.file_transfer);
    }
}

#[test]
fn queue_drops_unconfirmed_and_superseded_offers() {
    let mut q = super::DesktopOutbound::default();
    let ack = WireMessage::v1(MessageBody::FileClipboardAck(
        deskpane_protocol::FileClipboardAck {
            update_id: "offer".into(),
            host_seq: 1,
            applied: true,
            reason: None,
        },
    ));
    q.push(ack.clone());
    assert!(q.queue.is_empty());
    q.push(control(true));
    assert!(q.confirm(0, true).is_none());
    let grant = q.confirm(1, true).unwrap();
    q.queue.push(ack);
    q.push(control(false));
    q.push(control(true));
    assert!(q.confirm(1, true).is_none());
    assert!(grant.has_changed().is_err());
    let current = q.confirm(3, true).unwrap();
    while let Some(msg) = q.queue.pop() {
        assert!(matches!(msg.body, MessageBody::ControlState(_)));
    }
    let guard = super::RevokeOnDrop(Arc::new(parking_lot::Mutex::new(q)));
    drop(guard);
    assert!(current.has_changed().is_err());
}
