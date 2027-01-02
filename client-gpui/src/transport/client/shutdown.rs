use super::*;
use crate::transport::{BoxFuture, ConnectedTransport, TransportError};
use deskpane_protocol::{VirtualDisplayRequest, framing::encode_frame};
use tokio::io::{AsyncReadExt, DuplexStream, duplex};

pub(crate) const PIPE_CAPACITY: usize = 1024;

pub(crate) struct Pipe(pub(crate) Sender<DuplexStream>);

impl HostTransport for Pipe {
    fn name(&self) -> &'static str {
        "pipe"
    }

    fn connect<'a>(
        &'a self,
        _: &'a TransportTarget,
    ) -> BoxFuture<'a, Result<ConnectedTransport, TransportError>> {
        Box::pin(async move {
            let (client, peer) = duplex(PIPE_CAPACITY);
            self.0.send(peer).await.unwrap();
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

pub(crate) async fn connect(
    client: &HostSessionClient,
    peers: &Receiver<DuplexStream>,
    id: &str,
    modern: bool,
) -> DuplexStream {
    connect_with_policy(client, peers, id, modern.then_some(1)).await
}

pub(crate) async fn connect_with_policy(
    client: &HostSessionClient,
    peers: &Receiver<DuplexStream>,
    id: &str,
    policy: Option<u64>,
) -> DuplexStream {
    connect_with_heartbeat(client, peers, id, policy, 60000).await
}

pub(super) async fn connect_with_heartbeat(
    client: &HostSessionClient,
    peers: &Receiver<DuplexStream>,
    id: &str,
    policy: Option<u64>,
    heartbeat_interval_ms: u32,
) -> DuplexStream {
    connect_with_epoch(client, peers, id, policy, heartbeat_interval_ms, None).await
}

pub(crate) async fn connect_with_epoch(
    client: &HostSessionClient,
    peers: &Receiver<DuplexStream>,
    id: &str,
    policy: Option<u64>,
    heartbeat_interval_ms: u32,
    text_control_epoch: Option<u64>,
) -> DuplexStream {
    client.connect(record(id), "client".into(), "client".into());
    let mut peer = peers.recv().await.unwrap();
    welcome(&mut peer, id, policy, heartbeat_interval_ms, text_control_epoch).await;
    peer
}

fn record(id: &str) -> PairedHostRecord {
    PairedHostRecord {
        host_id: id.into(),
        host_name: id.into(),
        address: "fixture".into(),
        port: 1,
        cert_fingerprint: "test".into(),
        auth_token: "test".into(),
        clipboard_enabled: true,
        selected_display_id: None,
        client_id: None,
        wake_interfaces: Vec::new(),
        power_capable: None,
    }
}

async fn welcome(
    mut peer: impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    id: &str,
    policy: Option<u64>,
    heartbeat_interval_ms: u32,
    text_control_epoch: Option<u64>,
) {
    assert!(matches!(
        read_message(&mut peer).await.unwrap().unwrap().body,
        MessageBody::Hello(_)
    ));
    let welcome = Welcome {
        session_id: id.into(),
        host_id: id.into(),
        host_name: id.into(),
        capabilities: Capabilities {
            file_clipboard: true,
            file_clipboard_state: policy.is_some(),
            clipboard_policy: policy,
            text_control_epoch,
            // Allow desktop access in Connected despite the empty fixture display list.
            virtual_display: true,
            ..Default::default()
        },
        control_enabled: true,
        clipboard_enabled: policy != Some(0),
        selected_display: None,
        displays: vec![],
        route_ticket: None,
        heartbeat_interval_ms,
        heartbeat_timeout_ms: 120000,
        file_transfer: None,
        terminal: None,
        app_catalog: None,
        remote_app: None,
        physical_interfaces: None,
    };
    write_message(&mut peer, &WireMessage::v1(MessageBody::Welcome(welcome)))
        .await
        .unwrap();
    assert!(matches!(
        read_message(&mut peer).await.unwrap().unwrap().body,
        MessageBody::Ping(_)
    ));
}

/// The grant for copied text, once the client has read the Welcome. A stream
/// that will never carry text again fails here instead of waiting forever.
pub(crate) async fn text_grant(client: &HostSessionClient) -> TextGrant {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(grant) = client.grant_clipboard_text() {
                return grant;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }).await.expect("this stream does not allow text")
}

pub(super) fn remove() -> WireMessage {
    WireMessage::v1(MessageBody::VirtualDisplay(VirtualDisplayRequest {
        mode: None,
        layout: Default::default(),
        exit: true,
    }))
}

#[tokio::test]
async fn explicit_exit_reaches_the_host_before_quic_close() {
    use deskpane_iroh::{ALPN_V2, Endpoint, EndpointAddr, EndpointTicket, RelayMode, iroh::endpoint::presets};
    if !deskpane_iroh::loopback_only() {
        let result = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "transport::client::shutdown::explicit_exit_reaches_the_host_before_quic_close"])
            .env(deskpane_iroh::LOOPBACK_VAR, "1")
            .output()
            .unwrap();
        let output = String::from_utf8_lossy(&result.stdout) + String::from_utf8_lossy(&result.stderr);
        assert!(result.status.success() && output.contains("1 passed"), "{output}");
        return;
    }
    tokio::time::timeout(Duration::from_secs(10), async {
        let dir = tempfile::tempdir().unwrap();
        let host = deskpane_iroh::confine(
            Endpoint::builder(presets::Minimal).alpns(vec![ALPN_V2.to_vec()]),
            RelayMode::Disabled, 0,
        ).unwrap().bind().await.unwrap();
        let addr = EndpointAddr::new(host.id()).with_ip_addr(host.bound_sockets()[0]);
        let id = format!("iroh:{}", host.id());
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "transport::client::shutdown::quitting_client", "--ignored"])
            .env("DESKPANE_EXIT_TEST_HOST", EndpointTicket::new(addr).to_string())
            .current_dir(dir.path())
            .spawn().unwrap();
        let connection = host.accept().await.unwrap().await.unwrap();
        let (mut send, mut recv) = connection.accept_bi().await.unwrap();
        welcome(tokio::io::join(&mut recv, &mut send), &id, None, 60000, None).await;
        write_message(&mut send, &WireMessage::v1(MessageBody::ClipboardAck(ClipboardAck {
            update_id: "quit".into(), host_seq: 0, applied: false, reason: None,
        }))).await.unwrap();
        // Delay the Host beyond GPUI's 200 ms quit hook. The process must
        // still be around to deliver the request and hear the Host's FIN.
        tokio::time::sleep(Duration::from_millis(250)).await;
        assert!(child.try_wait().unwrap().is_none(), "client exited before the Host read the request");
        assert_eq!(read_message(&mut recv).await.unwrap(), Some(remove()));
        assert_eq!(read_message(&mut recv).await.unwrap(), None);
        assert!(connection.close_reason().is_none());
        send.finish().unwrap();
        // Keep polling the endpoint while the child receives FIN. Its process
        // can exit before a separate connection-close packet is transmitted.
        let status = tokio::task::spawn_blocking(move || child.wait()).await.unwrap().unwrap();
        assert!(status.success());
        host.close().await;
    }).await.unwrap();
}

#[tokio::test]
#[ignore = "launched by the QUIC exit test"]
async fn quitting_client() {
    use crate::transport::IrohTransport;
    let Ok(ticket) = std::env::var("DESKPANE_EXIT_TEST_HOST") else { return };
    let addr = deskpane_iroh::parse_ticket(&ticket).unwrap();
    assert!(deskpane_iroh::loopback_only() && addr.ip_addrs().all(|a| a.ip().is_loopback()));
    let dir = tempfile::tempdir().unwrap();
    let (client, events) = HostSessionClient::new(Arc::new(IrohTransport::new(dir.path().join("client.key"))));
    client.connect(PairedHostRecord {
        address: format!("iroh:{ticket}"),
        port: 0,
        cert_fingerprint: addr.id.to_string(),
        ..record(&format!("iroh:{}", addr.id))
    }, "client".into(), "client".into());
    tokio::time::timeout(Duration::from_secs(8), async {
        while !matches!(events.recv().await.unwrap(), HostClientEvent::ClipboardAck(..)) {}
        client.disconnect_after_sending(remove());
        client.disconnect(); // App quit can follow an earlier desktop exit.
        tokio::time::timeout(Duration::from_millis(850), client.wait_for_shutdown()).await.unwrap();
    }).await.unwrap();
}

#[tokio::test]
async fn quit_waits_for_all_desktops_with_one_budget() {
    let (tx, peers) = async_channel::unbounded();
    let (client, _events) = HostSessionClient::new(Arc::new(Pipe(tx)));
    let mut held = Vec::new();
    let start = Instant::now();
    for id in ["one", "two", "three"] {
        let mut peer = connect(&client, &peers, id, false).await;
        client.disconnect_after_sending(remove());
        assert_eq!(read_message(&mut peer).await.unwrap(), Some(remove()));
        held.push(peer);
    }
    client.wait_for_shutdown().await;
    assert!(start.elapsed() < Duration::from_millis(850));
    for mut peer in held {
        assert!(tokio::io::AsyncWriteExt::write_all(&mut peer, &[1]).await.is_err());
    }
}

#[tokio::test]
async fn explicit_exit_reaches_the_host_before_tls_close() {
    use deskpane_host::{config::HostStore, server::build_tls_acceptor};
    tokio::time::timeout(Duration::from_secs(10), async {
        let dir = tempfile::tempdir().unwrap();
        let tls = HostStore::new(dir.path()).unwrap().load_or_generate_tls("fixture").unwrap();
        let acceptor = build_tls_acceptor(&tls).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (client, _events) = HostSessionClient::with_default_tls();
        client.connect(PairedHostRecord {
            address: "127.0.0.1".into(),
            port: listener.local_addr().unwrap().port(),
            cert_fingerprint: tls.fingerprint_sha256,
            ..record("tls")
        }, "client".into(), "client".into());
        let mut peer = acceptor.accept(listener.accept().await.unwrap().0).await.unwrap();
        welcome(&mut peer, "tls", None, 60000, None).await;
        client.disconnect_after_sending(remove());
        assert_eq!(read_message(&mut peer).await.unwrap(), Some(remove()));
        // A bare TCP close without TLS close_notify is an unexpected EOF.
        assert_eq!(peer.read(&mut [0]).await.unwrap(), 0);
    }).await.unwrap();
}

/// Observe the writer without moving any queued messages.
pub(crate) fn write_progress(client: &HostSessionClient) -> (usize, bool) {
    let active = client.active.lock();
    let out = active.as_ref().unwrap().outbound.lock();
    (out.queue.len(), out.writing_text.is_some())
}

pub(crate) async fn block_write(client: &HostSessionClient, old: &mut DuplexStream) -> Vec<u8> {
    let msg = WireMessage::v1(MessageBody::ClipboardAck(ClipboardAck {
        update_id: "flight".into(),
        host_seq: 0,
        applied: false,
        reason: Some("x".repeat(4096)),
    }));
    let frame = encode_frame(&msg).unwrap();
    client.send(msg);
    // Reading the header proves writing has started. The frame cannot fit
    // in the pipe until the receiver resumes below.
    let mut header = [0; 4];
    old.read_exact(&mut header).await.unwrap();
    assert_eq!(header, frame[..4]);

    frame
}

#[tokio::test]
async fn last_window_waits_for_desktop_exit() {
    use gpui_kit::{AnyWindowHandle, Empty, QuitMode, TestAppContext};
    use std::{cell::Cell, rc::Rc};
    for (tray, connected, silent) in [(true, true, false), (false, false, false),
        (false, true, false), (false, true, true)] {
        let (tx, peers) = async_channel::unbounded();
        let (client, _events) = HostSessionClient::new(Arc::new(Pipe(tx)));
        let client = Arc::new(client);
        let mut app = TestAppContext::single();
        let main: AnyWindowHandle = app.add_window(|_, _| Empty).into();
        let desktop: AnyWindowHandle = app.add_window(|_, _| Empty).into();
        // The GPUI test platform ignores quit(). Observe the handoff to
        // the app's async quit path, simulating GPUI's 200 ms limit otherwise.
        let deferred = Rc::new(Cell::new(false));
        app.update(|cx| {
            cx.set_quit_mode(if tray { QuitMode::Explicit } else { QuitMode::LastWindowClosed });
            let flag = deferred.clone();
            crate::ui::controller::AppController::watch_last_window(
                cx, client.clone(), || true, move || !tray, move |_| flag.set(true),
            );
        });
        let peer = if connected { Some(connect(&client, &peers, "last", true).await) } else { None };
        app.update(|cx| main.update(cx, |_, w, _| w.remove_window()).unwrap());
        assert!(!deferred.get());
        let Some(mut peer) = peer else {
            app.update(|cx| desktop.update(cx, |_, w, _| w.remove_window()).unwrap());
            assert!(!deferred.get());
            continue;
        };
        let frame = block_write(&client, &mut peer).await;
        let start = Instant::now();
        client.disconnect_after_sending(remove());
        app.update(|cx| desktop.update(cx, |_, w, _| w.remove_window()).unwrap());
        if tray {
            assert!(!deferred.get());
            continue;
        }
        let budget = Duration::from_millis(if deferred.get() { 850 } else { 200 });
        let host = async {
            let mut payload = vec![0; frame.len() - 4];
            peer.read_exact(&mut payload).await.unwrap();
            assert_eq!(payload, frame[4..]);
            assert_eq!(read_message(&mut peer).await.unwrap(), Some(remove()));
            assert_eq!(read_message(&mut peer).await.unwrap(), None);
            // Later than GPUI waits. The client takes 500 ms for this end, but
            // only 250 ms for the frame above.
            tokio::time::sleep_until((start + Duration::from_millis(220)).into()).await;
            if !silent { tokio::io::AsyncWriteExt::shutdown(&mut peer).await.unwrap(); }
        };
        tokio::time::timeout(budget, async {
            tokio::join!(host, client.wait_for_shutdown());
        }).await.expect("process quit before the desktop finished");
        if silent { assert!(start.elapsed() >= Duration::from_millis(500)); }
        assert!(start.elapsed() < Duration::from_millis(850));
    }
}

#[tokio::test]
async fn blocked_desktop_shutdown() {
    #[cfg(target_os = "macos")]
    NativeBridge::isolate_test_process();
    tokio::time::timeout(Duration::from_secs(6), async {
        for explicit in [false, true] {
            let (tx, peers) = async_channel::unbounded();
            let (client, _events) = HostSessionClient::new(Arc::new(Pipe(tx)));
            let mut old = connect(&client, &peers, "old", true).await;
            let frame = block_write(&client, &mut old).await;
            client.send(WireMessage::v1(MessageBody::Ping(Ping {
                seq: 42,
                sent_at_ms: 0,
            })));
            let cleanup = [
                MessageBody::StopAudioStream(deskpane_protocol::StopAudioStream { stream_id: 1 }),
                MessageBody::StopStream(deskpane_protocol::StopStream { stream_id: 0 }),
                MessageBody::ReleaseAllInput(deskpane_protocol::ReleaseAllInput { reason: "exit".into() }),
                MessageBody::Gamepad(deskpane_protocol::GamepadMessage { state: None, video_epoch: None }),
            ].map(WireMessage::v1);
            client.send_batch(cleanup.to_vec());
            if explicit {
                client.disconnect_after_sending(remove());
            } else {
                client.disconnect();
            }
            client.disconnect_after_sending(remove());
            let mut new = connect(&client, &peers, "new", true).await;
            let mut payload = vec![0; frame.len() - 4];
            old.read_exact(&mut payload).await.unwrap();
            assert_eq!(payload, frame[4..]);
            for msg in cleanup {
                assert_eq!(read_message(&mut old).await.unwrap(), Some(msg));
            }
            let mut tail = Vec::new();
            old.read_to_end(&mut tail).await.unwrap();
            assert_eq!(
                tail,
                if explicit {
                    encode_frame(&remove()).unwrap()
                } else {
                    vec![]
                }
            );
            client.disconnect();
            let mut other = vec![];
            new.read_to_end(&mut other).await.unwrap();
            assert!(other.is_empty());
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn failed_or_stalled_write_cannot_hold_a_closing_session() {
    #[cfg(target_os = "macos")]
    NativeBridge::isolate_test_process();
    tokio::time::timeout(Duration::from_secs(4), async {
        let (tx, peers) = async_channel::unbounded();
        let (client, _events) = HostSessionClient::new(Arc::new(Pipe(tx)));
        for fail in [true, false] {
            let mut old = connect(&client, &peers, "old", true).await;
            let closed = client.active.lock().as_ref().unwrap().cancel_tx.clone();
            let frame = block_write(&client, &mut old).await;
            client.disconnect_after_sending(remove());
            if fail {
                drop(old);
                closed.closed().await;
            } else {
                // Leave a full pipe unread until the writer exits on its own.
                closed.closed().await;
                let mut tail = vec![];
                old.read_to_end(&mut tail).await.unwrap();
                assert!(tail.len() < frame.len() - 4 && frame[4..].starts_with(&tail));
            }
        }
        let mut new = connect(&client, &peers, "new", true).await;
        let closed = client.active.lock().as_ref().unwrap().cancel_tx.clone();
        client.disconnect_after_sending(remove());
        let mut tail = vec![];
        new.read_to_end(&mut tail).await.unwrap();
        assert_eq!(tail, encode_frame(&remove()).unwrap());
        // The Host can still report a status after our FIN. Leaving its
        // side open forever must not keep this connection alive.
        write_message(&mut new, &WireMessage::v1(MessageBody::Ping(Ping {
            seq: 42, sent_at_ms: 0,
        }))).await.unwrap();
        tokio::time::timeout(Duration::from_secs(1), closed.closed()).await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn outbound_file_offers_require_the_current_connections_confirmation() {
    #[cfg(target_os = "macos")]
    NativeBridge::isolate_test_process();
    tokio::time::timeout(Duration::from_secs(5), async {
        let (tx, peers) = async_channel::unbounded();
        let (client, events) = HostSessionClient::new(Arc::new(Pipe(tx)));
        let msg = WireMessage::v1(MessageBody::FileClipboardUpdate(
            deskpane_protocol::FileClipboardUpdate {
                update_id: "offer".into(),
                source_device_id: "test".into(),
                host_seq: None,
                items: vec![deskpane_protocol::FileClipboardItem {
                    item_id: 1,
                    name: "sample.txt".into(),
                    is_dir: false,
                    size_bytes: 6,
                }],
                total_bytes: 6,
            },
        ));
        // An ordinary confirmation fences the same FIFO as the file offer.
        let marker = WireMessage::v1(MessageBody::ClipboardAck(ClipboardAck {
            update_id: "marker".into(),
            host_seq: 0,
            applied: true,
            reason: None,
        }));
        let assert_silent =
            async |peer: &mut DuplexStream, grant: &tokio::sync::watch::Receiver<()>| {
                client.send(msg.clone());
                client.send_file_clipboard(grant, msg.clone());
                client.send(marker.clone());
                assert_eq!(read_message(peer).await.unwrap(), Some(marker.clone()));
            };
        let set_state = async |peer: &mut DuplexStream, enabled| {
            write_message(
                peer,
                &WireMessage::v1(MessageBody::FileClipboardState {
                    revision: 1,
                    enabled,
                }),
            )
            .await
            .unwrap();
            loop {
                if let HostClientEvent::FileClipboardState(_, grant) = events.recv().await.unwrap()
                {
                    assert_eq!(grant.is_some(), enabled);
                    return grant;
                }
            }
        };
        let control = WireMessage::v1(MessageBody::ControlState(WireControlState {
            text_control_epoch: None,
            active: true,
            reason: "test".into(),
        }));
        let mut old = connect(&client, &peers, "old", true).await;
        client.send(control.clone());
        assert_eq!(read_message(&mut old).await.unwrap(), Some(control.clone()));
        let (_tx, unrelated) = tokio::sync::watch::channel(());
        assert_silent(&mut old, &unrelated).await;
        set_state(&mut old, false).await;
        assert_silent(&mut old, &unrelated).await;
        let first = set_state(&mut old, true).await.unwrap();
        client.send_file_clipboard(&first, msg.clone());
        assert_eq!(read_message(&mut old).await.unwrap(), Some(msg.clone()));
        set_state(&mut old, false).await;
        assert_silent(&mut old, &first).await;
        let second = set_state(&mut old, true).await.unwrap();
        assert_silent(&mut old, &first).await;
        client.send_file_clipboard(&second, msg.clone());
        assert_eq!(read_message(&mut old).await.unwrap(), Some(msg.clone()));
        let mut new = connect(&client, &peers, "new", true).await;
        client.send(control.clone());
        assert_eq!(read_message(&mut new).await.unwrap(), Some(control.clone()));
        let fresh = set_state(&mut new, true).await.unwrap();
        assert_silent(&mut new, &second).await;
        let mut legacy = connect(&client, &peers, "legacy", false).await;
        client.send(control.clone());
        assert_eq!(read_message(&mut legacy).await.unwrap(), Some(control));
        assert_silent(&mut legacy, &fresh).await;
        client.disconnect();
    })
    .await
    .unwrap();
}

// The writer signals only for Left::InDoubt. Pre-send the resume signal so
// observation does not introduce a wait between timeout and cleanup.
#[cfg(deskpane_isolated_tests)]
pub(crate) fn observe_timeout(client: &HostSessionClient) -> tokio::sync::oneshot::Receiver<()> {
    let (reached, expired) = tokio::sync::oneshot::channel();
    let (resume, wait) = tokio::sync::oneshot::channel();
    resume.send(()).unwrap();
    let active = client.active.lock();
    let mut out = active.as_ref().unwrap().outbound.lock();
    assert!(out.pause_cleanup.replace((reached, wait)).is_none());
    expired
}
