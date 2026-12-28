//! Isolated Mac only. Real controller events and authenticated loopback QUIC,
//! with both clipboards and the input destination in memory.
use super::*;
use crate::transport::{
    BoxFuture, BoxedHostStream, ConnectedTransport, HostTransport, IrohTransport, TransportError,
    TransportTarget,
    client::{
        shared_runtime,
        wire_log::{self, Wire},
    },
};
use core::prelude::v1::test;
use deskpane_host::config::PairedClient;
use deskpane_protocol::{ClipboardAck, framing::decode_frame};
use parking_lot::Mutex;
use std::{
    io,
    pin::Pin,
    task::{Context, Poll, Waker},
};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

#[path = "image_quic.rs"]
mod image_quic;

#[derive(Default)]
struct Board(i64, String);

impl LocalClipboard for Board {
    fn pending(&mut self) -> Option<i64> {
        None
    }
    fn change_count(&mut self) -> i64 {
        self.0
    }
    fn read_text(&mut self) -> ClipboardText {
        ClipboardText::Text(self.1.clone())
    }
    fn write_text(&mut self, text: &str) -> Option<i64> {
        self.1 = text.into();
        self.0 += 1;
        Some(self.0)
    }
}

#[derive(Default)]
struct Trace {
    dials: Vec<Instant>,
    first_connection: Option<tokio::sync::oneshot::Sender<deskpane_iroh::Connection>>,
    welcomes: Vec<(bool, Option<u64>)>,
    errors: usize,
    dropped: usize,
    // Once the prefix is accepted, record every byte until stream drop.
    body: Vec<u8>,
    accepted: Vec<u8>,
    limit: usize,
    blocked: Option<Waker>,
    released: bool,
    short: usize,
}

struct Limited(IrohTransport, Arc<Mutex<Trace>>);

fn check_loopback(target: &TransportTarget) {
    let addr = deskpane_iroh::parse_ticket(target.address.strip_prefix("iroh:").unwrap()).unwrap();
    assert!(addr.relay_urls().next().is_none());
    assert!(addr.ip_addrs().next().is_some() && addr.ip_addrs().all(|a| a.ip().is_loopback()));
}

impl HostTransport for Limited {
    fn name(&self) -> &'static str {
        self.0.name()
    }
    fn connect<'a>(
        &'a self,
        target: &'a TransportTarget,
    ) -> BoxFuture<'a, Result<ConnectedTransport, TransportError>> {
        Box::pin(async move {
            check_loopback(target);
            self.1.lock().dials.push(Instant::now());
            let mut c = self.0.connect(target).await?;
            if let Some(first) = self.1.lock().first_connection.take() {
                first.send(c.iroh_connection.clone().unwrap()).unwrap();
            }
            c.stream = Box::new(Stream(c.stream, self.1.clone()));
            Ok(c)
        })
    }
}

struct Stream(BoxedHostStream, Arc<Mutex<Trace>>);

impl Drop for Stream {
    fn drop(&mut self) {
        self.1.lock().dropped += 1;
    }
}

impl AsyncRead for Stream {
    fn poll_read(self: Pin<&mut Self>, cx: &mut Context<'_>, b: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().0).poll_read(cx, b)
    }
}

impl AsyncWrite for Stream {
    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().0).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().0).poll_shutdown(cx)
    }

    fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, bytes: &[u8]) -> Poll<io::Result<usize>> {
        let Stream(inner, trace) = self.get_mut();
        let mut t = trace.lock();
        let mut send = bytes;
        if let Ok(WireMessage {
            body: MessageBody::ClipboardUpdate(copy),
            ..
        }) = decode_frame(bytes)
        {
            match copy.text.as_str() {
                "DP-short" => send = &bytes[..10],
                "DP-zero" | "DP-cut" if t.body.is_empty() => {
                    t.limit = if copy.text == "DP-zero" { 0 } else { 10 };
                    t.body = bytes.to_vec();
                }
                _ => {}
            }
        }
        let tracked = !t.body.is_empty() && (t.limit > 0 || bytes == t.body);
        if tracked && !t.released {
            let room = t.limit - t.accepted.len();
            if room == 0 {
                t.blocked = Some(cx.waker().clone());
                return Poll::Pending;
            }
            send = &bytes[..room.min(bytes.len())];
        }
        let result = Pin::new(inner).poll_write(cx, send);
        if let Poll::Ready(Ok(n)) = result {
            if tracked {
                t.accepted.extend_from_slice(&bytes[..n]);
            } else if send.len() < bytes.len() {
                t.short += 1;
            }
        }
        result
    }
}

struct HeldAck {
    session_id: u64,
    ack: ClipboardAck,
}

struct Fixture {
    host: Arc<HostRuntime>,
    desktop: Arc<MockDesktopBackend>,
    changes: tokio::sync::broadcast::Receiver<String>,
    trace: Arc<Mutex<Trace>>,
    acks: Receiver<HeldAck>,
    ui: async_channel::Sender<HostClientEvent>,
}

impl Fixture {
    fn keys(&self, key: KeyCode) -> Vec<bool> {
        self.desktop
            .recorded_inputs()
            .into_iter()
            .filter_map(|i| match i {
                RecordedInput::Key {
                    key: k,
                    pressed,
                    repeat: false,
                } if k == key => Some(pressed),
                _ => None,
            })
            .collect()
    }

    fn switch(&self, on: bool) {
        shared_runtime()
            .block_on(self.host.set_clipboard_allowed(on))
            .unwrap();
    }

    fn deliver(&self, held: &HeldAck) {
        self.ui
            .try_send(HostClientEvent::ClipboardAck(held.session_id, held.ack.clone()))
            .unwrap();
    }

    fn quiet(&mut self) {
        assert!(matches!(
            self.changes.try_recv(),
            Err(tokio::sync::broadcast::error::TryRecvError::Empty)
        ));
        assert!(self.acks.is_empty());
    }
}

impl Session<'_, Fixture> {
    fn put(&mut self, text: &str) {
        self.ctrl.update(self.app, |ctrl, _| {
            ctrl.local_clipboard.write_text(text).unwrap();
        });
    }

    fn start_copy(&mut self, name: &str) {
        self.put(name);
        self.shortcut();
        assert!(self.waiting());
        assert!(
            self.ctrl
                .read_with(self.app, |ctrl, _| ctrl.clipboard_controller.unconfirmed())
        );
    }

    fn acknowledged(&mut self, name: &str, old: Option<&HeldAck>) -> HeldAck {
        let before = self.host.keys(KeyCode::KeyV);
        self.start_copy(name);
        let acks = self.host.acks.clone();
        self.until("actual Host acknowledgment", |_| !acks.is_empty());
        let held = acks.try_recv().unwrap();
        assert!(held.ack.applied);
        assert_eq!(self.host.changes.try_recv().unwrap(), name);
        if let Some(old) = old {
            assert_ne!(old.ack.update_id, held.ack.update_id);
            self.host.deliver(old);
            self.app.run_until_parked();
            assert!(self.host.ui.is_empty());
        }
        assert!(self.waiting());
        assert!(
            self.ctrl
                .read_with(self.app, |ctrl, _| ctrl.clipboard_controller.unconfirmed())
        );
        assert_eq!(self.host.keys(KeyCode::KeyV), before);
        self.host.deliver(&held);
        let desktop = self.host.desktop.clone();
        self.until("confirmed shortcut", |ctrl| {
            !ctrl.clipboard_controller.unconfirmed()
                && ctrl.input_controller.paste_waiting_since().is_none()
                && desktop
                    .recorded_inputs()
                    .iter()
                    .filter(|i| {
                        matches!(
                            i,
                            RecordedInput::Key {
                                key: KeyCode::KeyV,
                                ..
                            }
                        )
                    })
                    .count()
                    >= before.len() + 2
        });
        self.host.deliver(&held);
        self.app.run_until_parked();
        assert_eq!(
            self.host.keys(KeyCode::KeyV),
            [before, vec![true, false]].concat()
        );
        self.host.quiet();
        held
    }

    fn interrupt(&mut self, limit: usize) {
        let trace = self.host.trace.clone();
        {
            let mut t = trace.lock();
            t.body.clear();
            t.accepted.clear();
            t.released = false;
        }
        self.start_copy(if limit == 0 { "DP-zero" } else { "DP-cut" });
        self.until("backpressure", |_| trace.lock().blocked.is_some());
        assert_eq!(trace.lock().accepted.len(), limit);
        assert!(self.waiting());
        // The shortcut's modifier release is already queued behind the copy.
        self.host.switch(false);
        self.until("withdrawal", |ctrl| !ctrl.access.lease.permitted());
        assert!(!self.waiting());
        self.until("no pending copy", |ctrl| !ctrl.clipboard_controller.unconfirmed());
    }

    fn resume(&mut self, old: &HeldAck) {
        self.put("DP-closed");
        self.until("blocked poll", |ctrl| {
            assert!(ctrl.host_link().is_connected() && !ctrl.access.lease.permitted());
            true
        });
        self.host.deliver(old);
        self.app.run_until_parked();
        assert!(!self.waiting());
        self.host.switch(true);
        self.until("new grant", |ctrl| ctrl.access.lease.permitted());
        self.host.quiet();
    }
}

fn isolate() {
    NativeBridge::isolate_test_process();
    assert!(deskpane_iroh::loopback_only() && !NativeBridge::clipboard_supported());
}

fn loopback_host(
    desktop: Arc<dyn DesktopBackend>,
) -> (tempfile::TempDir, Arc<HostRuntime>, IrohServer, PairedHostRecord, IrohTransport) {
    loopback_with_updater(desktop, None)
}

fn loopback_with_updater(
    desktop: Arc<dyn DesktopBackend>,
    updater: Option<deskpane_host::update::Prepare>,
) -> (tempfile::TempDir, Arc<HostRuntime>, IrohServer, PairedHostRecord, IrohTransport) {
    let rt = shared_runtime();
    let dir = tempfile::tempdir().unwrap();
    let key = crate::platform::profile_dir().join("client_iroh.key");
    let store = HostStore::new(dir.path()).unwrap();
    let mut state = store.load_state().unwrap();
    state.paired_clients.push(PairedClient {
        kind: Default::default(),
        client_id: deskpane_iroh::device_id(deskpane_iroh::load_secret(&key).unwrap().public()),
        client_name: "fixture".into(),
        auth_token: "fixture".into(),
        clipboard_enabled: true,
        file_transfer_enabled: false,
        gamepad_enabled: false,
        gamepad_revision: 0,
        terminal_enabled: false,
        paired_at_unix: 1,
    });
    store.save_state(&state).unwrap();
    let mut host = HostRuntime::new(store, state, desktop, false, None);
    host.updater = updater;
    host.video_stream_provider = None;
    host.audio_stream_provider = None;
    host.scene_source = None;
    host.gamepad_source = None;
    let host = Arc::new(host);
    let server = rt
        .block_on(IrohServer::start_with_options(host.clone(), 0, true))
        .unwrap()
        .unwrap();
    assert!(matches!(server.bound_sockets().as_slice(), [addr] if addr.ip().is_loopback()));
    let start = Instant::now();
    while server.status().ticket.is_none() {
        assert!(start.elapsed() < Duration::from_secs(5));
        std::thread::sleep(Duration::from_millis(10));
    }
    let status = server.status();
    assert!(!status.mdns && status.relay_url.is_none());
    let record = PairedHostRecord {
        host_id: format!("iroh:{}", status.endpoint_id),
        host_name: "fixture".into(),
        address: format!("iroh:{}", status.ticket.unwrap()),
        port: 0,
        cert_fingerprint: status.endpoint_id,
        auth_token: "fixture".into(),
        clipboard_enabled: true,
        selected_display_id: None,
    };

    (dir, host, server, record, IrohTransport::new(key))
}

/// Use real bound sockets and local Host replies for the watchdog probes.
/// Each restart shares the same temporary TLS and QUIC keys.
fn check_foreground_bindings() {
    use crate::update::install::watchdog::exercise_probe;
    use deskpane_host::local::{ForegroundHost, ForegroundOptions, Request};
    use std::net::UdpSocket;
    assert!(deskpane_iroh::loopback_only());
    let dir = tempfile::tempdir().unwrap();
    let store = HostStore::new(dir.path()).unwrap();
    let original = store.load_state().unwrap();
    let bind = |port| UdpSocket::bind(("127.0.0.1", port)).unwrap();
    let probe = |configured: u16| {
        std::fs::write(dir.path().join("iroh.json"),
            format!(r#"{{"relay_url":"off","bind_port":{configured}}}"#)).unwrap();
        let host = ForegroundHost::start(ForegroundOptions {
            dir: dir.path().to_owned(),
            listen: ([127, 0, 0, 1], 0).into(),
            desktop: Arc::new(MockDesktopBackend::default()),
            input_error: Box::new(|| None),
            ordinary: || true,
            configure: Box::new(|_| {}),
        }).unwrap();
        let start = Instant::now();
        loop {
            let status = host.call(Request::PanelStatus {}).unwrap();
            if let Some(ticket) = status.iroh.unwrap().ticket {
                let addr = deskpane_iroh::parse_ticket(&ticket).unwrap();
                let port = addr.ip_addrs().next().unwrap().port();
                return (status.foreground.unwrap(), port);
            }
            assert!(start.elapsed() < Duration::from_secs(5));
            std::thread::sleep(Duration::from_millis(10));
        }
    };
    let port = bind(0).local_addr().unwrap().port();
    let (fixed, actual) = probe(port);
    assert_eq!(actual, port);
    assert_eq!(fixed.fixed_quic_port, Some(port));
    let mut changed = original.clone();
    changed.host_id = "different-host".into();
    store.save_state(&changed).unwrap();
    let (wrong, _) = probe(port);
    assert_eq!(wrong, deskpane_host::local::ForegroundBinding {
        host_id: changed.host_id, ..fixed.clone()
    });
    exercise_probe(fixed.clone(), Some(wrong), false);
    store.save_state(&original).unwrap();

    let _busy = bind(port);
    let (fallback, actual) = probe(port);
    assert_ne!(actual, port);
    assert_eq!(fallback, deskpane_host::local::ForegroundBinding {
        fixed_quic_port: None, ..fixed.clone()
    });
    exercise_probe(fixed, Some(fallback.clone()), false);
    let _previous = bind(actual);
    let (next, changed_port) = probe(port);
    assert_ne!(actual, changed_port);
    exercise_probe(fallback, Some(next), true);

    let (dynamic, actual) = probe(0);
    let _previous = bind(actual);
    let (next, changed_port) = probe(0);
    assert_ne!(actual, changed_port);
    assert_eq!(dynamic.fixed_quic_port, None);
    exercise_probe(dynamic, Some(next), true);
}

/// Simulate an installer that had to put the previous executable back.
/// The same paired Host comes back on the same loopback address. The
/// controller must keep retrying without changing its saved preference.
#[test]
fn host_update_reconnects_and_detects_rollback() {
    isolate();
    check_foreground_bindings();
    exercise_recovery(Recovery::Rollback);
}

#[test]
fn host_update_expiry_discards_late_welcome_routes_and_commit() {
    isolate();
    exercise_recovery(Recovery::Late);
}

#[test]
fn host_update_retries_after_a_delayed_stop() {
    isolate();
    exercise_recovery(Recovery::Staging);
}

#[derive(Clone, Copy, PartialEq)]
enum Recovery {
    Rollback,
    Late,
    Staging,
}

fn exercise_recovery(scenario: Recovery) {
    use deskpane_host::update::{Outcome, Prepared};
    use deskpane_protocol::HostUpdate;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const TARGET: &str = "999.0.0";
    static INSTALLS: AtomicUsize = AtomicUsize::new(0);
    let (dir, host, server, record, transport) = loopback_with_updater(
        Arc::new(MockDesktopBackend::default()),
        Some(|_, action| Box::pin(async move {
            Ok(match action {
                HostUpdate::Check => Outcome::Available(TARGET.into()),
                HostUpdate::Install => Outcome::Ready(Prepared {
                    version: TARGET.into(),
                    install: Box::new(|| {
                        INSTALLS.fetch_add(1, Ordering::SeqCst);
                        Ok(())
                    }),
                }),
            })
        })),
    );
    let trace = Arc::new(Mutex::new(Trace::default()));
    let (first, connection) = tokio::sync::oneshot::channel();
    let staging = scenario == Recovery::Staging;
    if staging {
        trace.lock().first_connection = Some(first);
    }
    let (client, events) = HostSessionClient::new(Arc::new(Limited(transport, trace.clone())));
    client.set_local_clipboard(true);
    // All instances use one binary. Translate the replacement's version in
    // Welcome and its real commit notice, leaving the predecessor untouched.
    let (tx, incoming) = async_channel::unbounded();
    let (hold, held) = async_channel::bounded(1);
    let original = record.clone();
    let port = server.bound_sockets()[0].port();
    let alternate = if port == 39450 { 39451 } else { 39450 };
    shared_runtime().spawn(async move {
        let mut welcomes = 0;
        let replacement = if staging { 3 } else { 2 };
        while let Ok(mut event) = events.recv().await {
            if let HostClientEvent::Connected { welcome, routes, .. } = &mut event {
                welcomes += 1;
                if staging && welcomes == 2 {
                    assert!(welcome.capabilities.host_update_commit);
                    *routes = Some(Box::new(crate::transport::RouteRefresh::changed_loopback_route(&original, alternate)));
                }
                if welcomes == replacement {
                    assert!(welcome.capabilities.host_update_commit);
                    welcome.capabilities.host_update = Some(TARGET.to_owned());
                    if scenario == Recovery::Late {
                        hold.try_send(event).unwrap();
                        break;
                    }
                    if !staging {
                        welcome.displays.clear();
                        welcome.selected_display = None;
                        welcome.capabilities.virtual_display = false;
                    }
                }
            }
            if staging && let HostClientEvent::HostUpdateStatus(_, deskpane_protocol::HostUpdateStatus::Committed { version }) = &mut event {
                if welcomes == 2 {
                    assert_eq!(version, deskpane_host::VERSION);
                    hold.try_send(event).unwrap();
                    continue;
                }
                assert_eq!(welcomes, 3);
                *version = TARGET.into();
            }
            if tx.try_send(event).is_err() {
                break;
            }
        }
    });
    let mut app = TestAppContext::single();
    app.update(gpui_kit::init);
    let ctrl = app.new(|cx| AppController::new(None, None, cx));
    ctrl.update(&mut app, |ctrl, cx| {
        ctrl.host_client = Arc::new(client);
        ctrl._host_task = AppController::spawn_host_events(incoming, cx);
        ctrl.local_clipboard = Box::new(Board::default());
    });
    let mut s = Session { app: &mut app, ctrl, host: () };
    let id = &record.host_id;
    s.save(&record);
    s.connect(id);
    s.ctrl.update(s.app, |ctrl, cx| {
        assert!(!ctrl.auto_reconnect);
        assert_eq!(ctrl.host_software(id).2, Some(HostUpdate::Check));
        assert_eq!(ctrl.host_software("other").2, None);
        ctrl.request_host_update(id, HostUpdate::Check, cx);
    });
    s.until("update offered", |ctrl| ctrl.host_software(id).2 == Some(HostUpdate::Install));
    s.ctrl.update(s.app, |ctrl, cx| {
        ctrl.request_host_update(id, HostUpdate::Install, cx);
        ctrl.request_host_update(id, HostUpdate::Install, cx);
        assert_eq!(ctrl.host_software(id).2, None);
    });
    s.until("restart announced", |ctrl| {
        ctrl.host_update.restarting(Some(id)) && INSTALLS.load(Ordering::SeqCst) == 1
    });
    let pairing = s.ctrl.read_with(s.app, |ctrl, _| ctrl.store_data.hosts[0].clone());
    let rt = shared_runtime();
    if staging {
        // Lose the link without stopping the outgoing Host or its listener.
        rt.block_on(connection).unwrap().close(0u32.into(), b"staging");
        s.until("outgoing Host during staging", |ctrl| ctrl.is_host_connected_for(id) && !held.is_empty());
        s.ctrl.update(s.app, |ctrl, cx| {
            ctrl.handle_host_event(held.try_recv().unwrap(), cx);
            assert_eq!(ctrl.store_data.hosts[0].address, pairing.address);
            assert_eq!(ctrl.pairing_store.load().hosts[0].address, pairing.address);
            assert!(!ctrl.auto_reconnect && ctrl.host_update.restarting(Some(id)));
            assert_eq!(ctrl.host_software(id).0, Some(tr::host_update_version(deskpane_host::VERSION)));
            assert_eq!(ctrl.host_software(id).1, Some(tr::host_update_restart(TARGET)));
            assert_eq!(ctrl.host_software(id).2, None);
            ctrl.request_host_update(id, HostUpdate::Install, cx);
            assert_eq!(trace.lock().dials.len(), 2);
        });
    }
    rt.block_on(server.shutdown());
    s.until("link lost", |ctrl| matches!(ctrl.host_link(), HostLink::Error(_)));
    s.until("Host retired", |_| host.active_session_client_id.try_lock().is_ok_and(|slot| slot.is_none()));
    drop(host);
    let store = HostStore::new(dir.path()).unwrap();
    let state = store.load_state().unwrap();
    let mut candidate = HostRuntime::new(store, state, Arc::new(MockDesktopBackend::default()), false, None);
    let (commit, pending) = tokio::sync::watch::channel(false);
    candidate.update_committed = pending;
    candidate.video_stream_provider = None;
    candidate.audio_stream_provider = None;
    candidate.scene_source = None;
    candidate.gamepad_source = None;
    let candidate = Arc::new(candidate);
    // The previous QUIC tasks can still be draining after the desktop
    // slot clears. A fallback port would put this fixture out of reach.
    let restart = |runtime| {
        let start = Instant::now();
        while let Err(err) = std::net::UdpSocket::bind(("127.0.0.1", port)) {
            assert_eq!(err.kind(), io::ErrorKind::AddrInUse);
            assert!(start.elapsed() < Duration::from_secs(2), "UDP {port} still busy");
            std::thread::sleep(Duration::from_millis(10));
        }
        let server = rt.block_on(IrohServer::start_with_options(runtime, port, true)).unwrap().unwrap();
        assert_eq!(server.bound_sockets()[0].port(), port);
        server
    };
    let server = restart(candidate.clone());
    if staging {
        s.until("replacement after delayed stop", |ctrl| ctrl.is_host_connected_for(id));
        s.ctrl.read_with(s.app, |ctrl, _| {
            assert!(ctrl.host_update.restarting(Some(id)));
            assert_eq!(ctrl.host_software(id).0, Some(tr::host_update_version(TARGET)));
        });
        commit.send_replace(true);
        s.until("verified replacement", |ctrl| ctrl.host_software(id).1 == Some(tr::updated_to(TARGET)));
        s.ctrl.update(s.app, |ctrl, _| {
            assert!(!ctrl.auto_reconnect && !ctrl.host_update.restarting(Some(id)));
            assert_eq!(trace.lock().dials.len(), 3);
            assert_eq!(INSTALLS.load(Ordering::SeqCst), 1);
            let saved = ctrl.pairing_store.load();
            assert_eq!(saved.hosts[0].host_id, pairing.host_id);
            assert_eq!(saved.hosts[0].cert_fingerprint, pairing.cert_fingerprint);
            assert_eq!(saved.hosts[0].auth_token, pairing.auth_token);
            ctrl.disconnect_host();
        });
        rt.block_on(server.shutdown());
        return;
    }
    if scenario == Recovery::Late {
        s.until("recovery dial before expiry", |_| !held.is_empty());
        let mut connected = held.try_recv().unwrap();
        let HostClientEvent::Connected { session_id, routes, .. } = &mut connected else { unreachable!() };
        let session = *session_id;
        *routes = Some(Box::new(crate::transport::RouteRefresh::changed_loopback_route(&pairing, alternate)));
        s.ctrl.update(s.app, |ctrl, cx| {
            assert!(ctrl.host_client.is_current_session(session));
            assert_eq!(ctrl.host_update.recovery_session, Some(session));
            assert!(!ctrl.auto_reconnect && ctrl.host_update.restarting(Some(id)));
            ctrl.host_update.expire(Instant::now() + Duration::from_secs(151));
            ctrl.handle_host_event(connected, cx);
            ctrl.handle_host_event(HostClientEvent::HostUpdateStatus(session,
                deskpane_protocol::HostUpdateStatus::Committed { version: TARGET.into() }), cx);
            assert_eq!(ctrl.host_software(id).1, Some(tr::host_update_unverified().into()));
            assert!(!ctrl.is_host_connected_for(id) && !ctrl.host_update.restarting(Some(id)));
            assert_eq!(ctrl.store_data.hosts[0].address, pairing.address);
            let disk = ctrl.pairing_store.load();
            assert_eq!(disk.hosts[0].address, pairing.address);
            assert_eq!(disk.hosts[0].cert_fingerprint, pairing.cert_fingerprint);
            assert_eq!(disk.hosts[0].auth_token, pairing.auth_token);
            assert_eq!(trace.lock().dials.len(), 2);
            assert_eq!(INSTALLS.load(Ordering::SeqCst), 1);
            ctrl.disconnect_host();
        });
        rt.block_on(server.shutdown());
        return;
    }
    s.until("provisional Welcome", |ctrl| ctrl.is_host_connected_for(id));
    s.ctrl.read_with(s.app, |ctrl, _| {
        assert!(!ctrl.auto_reconnect && ctrl.host_update.restarting(Some(id)));
        assert_eq!(ctrl.desired_control_state(), ControlState::ViewOnly);
        assert!(!ctrl.desktop_access.available && !ctrl.input_controller.has_control());
        assert_eq!(ctrl.store_data.hosts[0].address, pairing.address);
        assert_eq!(ctrl.host_software(id).0, Some(tr::host_update_version(TARGET)));
        assert_eq!(ctrl.host_software(id).1, Some(tr::host_update_restart(TARGET)));
        assert_eq!(ctrl.host_software(id).2, None);
    });
    rt.block_on(server.shutdown());
    s.until("rollback disconnect", |ctrl| matches!(ctrl.host_link(), HostLink::Error(_)));
    s.until("replacement retired", |_| candidate.active_session_client_id.try_lock().is_ok_and(|slot| slot.is_none()));
    drop(candidate);

    // A different Host ID on the same authenticated endpoint cannot update
    // the saved routes or satisfy verification, even if it claims commit.
    let store = HostStore::new(dir.path()).unwrap();
    let mut changed = store.load_state().unwrap();
    changed.host_id = "different-host".into();
    let provisional = tempfile::tempdir().unwrap();
    let other = HostStore::new(provisional.path()).unwrap();
    other.save_state(&changed).unwrap();
    std::fs::copy(dir.path().join("host_iroh.key"), provisional.path().join("host_iroh.key")).unwrap();
    let mut wrong = HostRuntime::new(other, changed, Arc::new(MockDesktopBackend::default()), false, None);
    wrong.video_stream_provider = None;
    wrong.audio_stream_provider = None;
    wrong.scene_source = None;
    wrong.gamepad_source = None;
    let wrong = Arc::new(wrong);
    let server = restart(wrong.clone());
    s.until("reject the provisional Host ID", |ctrl| {
        matches!(ctrl.host_link(), HostLink::Error(reason) if reason == tr::host_identity_changed())
    });
    s.ctrl.read_with(s.app, |ctrl, _| {
        assert!(!ctrl.auto_reconnect && ctrl.host_update.restarting(Some(id)));
        assert_eq!(ctrl.host_software(id).1, Some(tr::host_update_restart(TARGET)));
        let saved = &ctrl.store_data.hosts[0];
        assert_eq!(saved.host_id, pairing.host_id);
        assert_eq!(saved.address, pairing.address);
        assert_eq!(saved.cert_fingerprint, pairing.cert_fingerprint);
        assert_eq!(saved.auth_token, pairing.auth_token);
    });
    rt.block_on(server.shutdown());
    s.until("wrong Host retired", |_| wrong.active_session_client_id.try_lock().is_ok_and(|slot| slot.is_none()));
    drop(wrong);
    // An unrelated listener can now occupy the former Host port. Even a
    // successful TCP connection and GUI frame must leave rollback available.
    let occupied = std::net::TcpListener::bind(("127.0.0.1", port)).unwrap();
    let state_file = dir.path().join("host_state.json");
    let before = std::fs::read(&state_file).unwrap();
    let failed = deskpane_host::local::ForegroundHost::start(deskpane_host::local::ForegroundOptions {
        dir: dir.path().to_owned(),
        listen: occupied.local_addr().unwrap(),
        desktop: Arc::new(MockDesktopBackend::default()),
        input_error: Box::new(|| None),
        ordinary: || true,
        configure: Box::new(|_| {}),
    });
    assert!(failed.is_err());
    crate::update::install::watchdog::exercise_replacement(false);
    assert_eq!(std::fs::read(&state_file).unwrap(), before);
    drop(occupied);
    let store = HostStore::new(dir.path()).unwrap();
    let saved = store.load_state().unwrap();
    assert_eq!(saved.paired_clients[0].auth_token, record.auth_token);
    let mut restored = HostRuntime::new(store, saved, Arc::new(MockDesktopBackend::default()), false, None);
    restored.video_stream_provider = None;
    restored.audio_stream_provider = None;
    restored.scene_source = None;
    restored.gamepad_source = None;
    let server = restart(Arc::new(restored));
    s.until("automatic reconnection", |ctrl| ctrl.is_host_connected_for(id));
    s.ctrl.update(s.app, |ctrl, _| {
        assert!(!ctrl.auto_reconnect);
        assert!(ctrl.host_update.restarting(Some(id)));
        assert_eq!(ctrl.host_software(id).2, None);
        ctrl.host_update.expire(Instant::now() + Duration::from_secs(151));
        assert!(!ctrl.host_update.restarting(Some(id)));
        assert_eq!(ctrl.host_software(id).1, Some(tr::host_update_mismatch(TARGET)));
        assert_eq!(ctrl.desired_control_state(), ControlState::ViewOnly);
        assert!(!ctrl.input_controller.has_control());
        assert_eq!(trace.lock().dials.len(), 4);
        assert_eq!(INSTALLS.load(Ordering::SeqCst), 1);
        ctrl.disconnect_host();
    });
    rt.block_on(server.shutdown());
}

#[test]
fn a_partial_copy_ends_only_its_session() {
    isolate();
    let desktop = Arc::new(MockDesktopBackend::default());
    let (_dir, host, server, record, transport) = loopback_host(desktop.clone());
    let rt = shared_runtime();
    let trace = Arc::new(Mutex::new(Trace::default()));
    let (client, events) = HostSessionClient::new(Arc::new(Limited(transport, trace.clone())));
    client.set_local_clipboard(true);
    let (ui, rx) = async_channel::unbounded();
    let (hold, acks) = async_channel::unbounded();
    // Forward every lifecycle event without alteration. Only text ACKs wait.
    let tx = ui.clone();
    let observation = trace.clone();
    rt.spawn(async move {
        while let Ok(event) = events.recv().await {
            match event {
                HostClientEvent::ClipboardAck(session_id, ack) => {
                    hold.try_send(HeldAck { session_id, ack }).unwrap();
                    continue;
                }
                HostClientEvent::Connected { ref welcome, .. } => {
                    observation
                        .lock()
                        .welcomes
                        .push((welcome.clipboard_enabled, welcome.capabilities.clipboard_policy));
                }
                HostClientEvent::Disconnected { .. } => observation.lock().errors += 1,
                HostClientEvent::ClipboardPolicyChanged(_) => {
                    let mut t = observation.lock();
                    if let Some(waker) = t.blocked.take() {
                        t.released = true;
                        waker.wake();
                    }
                }
                _ => {}
            }
            if tx.try_send(event).is_err() {
                break;
            }
        }
    });
    let mut app = TestAppContext::single();
    app.update(gpui_kit::init);
    let ctrl = app.new(|cx| AppController::new(None, None, cx));
    ctrl.update(&mut app, |ctrl, cx| {
        assert!(ctrl.video_devices.is_empty() && ctrl.current_frame.is_none());
        assert!(ctrl.audio_snapshot.inputs.is_empty() && ctrl.audio_snapshot.outputs.is_empty());
        ctrl.host_client = Arc::new(client);
        ctrl._host_task = AppController::spawn_host_events(rx, cx);
        ctrl.local_clipboard = Box::new(Board::default());
    });
    let changes = desktop.subscribe_clipboard_changes();
    let mut s = Session {
        app: &mut app,
        ctrl,
        host: Fixture {
            host: host.clone(),
            desktop,
            changes,
            trace: trace.clone(),
            acks,
            ui,
        },
    };
    s.save(&record);
    s.connect(&record.host_id);
    assert!(!s.ctrl.read_with(s.app, |ctrl, _| ctrl.auto_reconnect));
    let mut old = s.acknowledged("DP-short", None);
    assert_eq!(trace.lock().short, 1);
    s.interrupt(0);
    s.resume(&old);
    old = s.acknowledged("DP-same-stream", Some(&old));
    {
        let t = trace.lock();
        assert!(t.accepted.is_empty() && t.released);
        assert_eq!((t.dials.len(), t.errors, t.dropped), (1, 0, 0));
    }

    let mut timing = Vec::new();
    for round in 1..=2 {
        if round == 2 {
            s.ctrl.update(s.app, |ctrl, _| {
                ctrl.edit_profile(Surface::Session, |p| p.auto_reconnect = true)
            });
        }
        s.ctrl.update(s.app, |ctrl, cx| {
            assert_eq!(ctrl.auto_reconnect, round == 2);
            ctrl.handle_bridge_event(
                BridgeEvent::RawKey(crate::bridge::RawKeyEvent {
                    captured: Instant::now(),
                    key: KeyCode::KeyA,
                    pressed: true,
                    is_repeat: false,
                    modifier_bits: 0,
                }),
                cx,
            );
        });
        let desktop = s.host.desktop.clone();
        s.until("held key", |_| {
            desktop
                .recorded_inputs()
                .iter()
                .filter(|i| {
                    matches!(
                        i,
                        RecordedInput::Key {
                            key: KeyCode::KeyA,
                            pressed: true,
                            ..
                        }
                    )
                })
                .count()
                == round
        });
        assert_eq!(s.host.keys(KeyCode::KeyA).len(), 2 * round - 1);
        let pastes = s.host.keys(KeyCode::KeyV);
        let previous = desktop.get_clipboard_text().unwrap();
        s.interrupt(10);
        s.until("visible link error", |ctrl| {
            matches!(ctrl.host_link(), HostLink::Error(_))
        });
        let lost = s.ctrl.read_with(s.app, |ctrl, _| {
            assert!(ctrl.last_connect_error.is_some() && !ctrl.input_controller.has_control());
            assert!(!ctrl.clipboard_controller.connected && !ctrl.manual_disconnect);
            ctrl.last_disconnect_at.unwrap()
        });
        s.until("Host releases the control slot", |_| {
            host.active_session_client_id
                .try_lock()
                .is_ok_and(|id| id.is_none())
        });
        assert_eq!(s.host.keys(KeyCode::KeyA), [true, false].repeat(round));
        assert_eq!(desktop.get_clipboard_text().unwrap(), previous);
        assert_eq!(s.host.keys(KeyCode::KeyV), pastes);
        s.host.quiet();
        {
            let mut t = trace.lock();
            assert_eq!((t.dials.len(), t.errors, t.dropped), (round, round, round));
            assert!(t.released && t.body.len() > 10);
            assert_eq!(t.accepted, t.body[..10]);
            t.body.clear();
        }
        if round == 1 {
            s.until("default leaves retry to the user", |ctrl| {
                assert!(matches!(ctrl.host_link(), HostLink::Error(_)));
                lost.elapsed() >= Duration::from_millis(4300)
            });
            assert_eq!(trace.lock().dials.len(), 1);
            timing.push(lost.elapsed().as_millis());
            s.ctrl.update(s.app, |ctrl, _| ctrl.retry_host_connection());
        }
        s.until("one retry", |ctrl| {
            assert_eq!(trace.lock().errors, round);
            assert!(lost.elapsed() < Duration::from_secs(8));
            ctrl.host_link().is_connected()
        });
        {
            let t = trace.lock();
            assert_eq!(t.dials.len(), round + 1);
            assert_eq!(t.welcomes[round], (false, Some(0)));
            if round == 2 {
                let dial = t.dials[round].duration_since(lost);
                assert!(dial >= Duration::from_secs(4));
                timing.extend([dial.as_millis(), lost.elapsed().as_millis()]);
            }
        }
        s.ctrl.read_with(s.app, |ctrl, _| {
            assert!(ctrl.input_controller.has_control());
            assert!(!ctrl.access.lease.permitted());
        });
        assert!(!s.waiting());
        s.resume(&old);
        assert_eq!(s.host.keys(KeyCode::KeyV), pastes);
        old = s.acknowledged(if round == 1 { "DP-manual" } else { "DP-auto" }, Some(&old));
    }
    let wire = wire_log::since(0);
    let copies: Vec<_> = wire
        .iter()
        .filter_map(|(_, w)| match w {
            Wire::Copy { name, .. } => Some(name.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(
        wire.iter()
            .filter(|(_, w)| matches!(w, Wire::Key(KeyCode::KeyA, true)))
            .count(),
        2
    );
    assert!(
        !wire
            .iter()
            .any(|(_, w)| matches!(w, Wire::Key(KeyCode::KeyA, false)))
    );
    assert_eq!(copies, ["DP-short", "DP-same-stream", "DP-manual", "DP-auto"]);
    assert_eq!(s.host.keys(KeyCode::KeyV), [true, false].repeat(4));
    assert_eq!(trace.lock().errors, 2);
    s.host.quiet();
    std::fs::write(
        crate::platform::profile_dir().join("recovery-ms"),
        format!("{} {} {}", timing[0], timing[1], timing[2]),
    )
    .unwrap();
    s.ctrl.update(s.app, |ctrl, _| ctrl.disconnect_host());
    rt.block_on(server.shutdown());
}

#[path = "text_policy.rs"]
mod text_policy;
