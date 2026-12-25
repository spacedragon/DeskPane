//! Single-session text tests under the isolated Mac runner.
use super::*;
use core::prelude::v1::test;
use deskpane_protocol::{
    ClipboardToggle, ClipboardUpdate, MessageBody, Ping, WireMessage, framing::encode_frame,
};
use std::future::Future;

#[derive(Default)]
struct Gate {
    waiting: Option<Waker>,
    released: bool,
    prefix: Vec<u8>,
    welcome: Option<u64>,
    notices: usize,
    policy_seen: Arc<tokio::sync::Notify>,
    forbidden: Vec<String>,
    echoes: Vec<u64>,
    started: Vec<String>,
    enabled_before_copy: bool,
}

struct Observed(IrohTransport, Arc<Mutex<Gate>>);
struct Writer(BoxedHostStream, Arc<Mutex<Gate>>);

impl HostTransport for Observed {
    fn name(&self) -> &'static str {
        self.0.name()
    }

    fn connect<'a>(
        &'a self,
        target: &'a TransportTarget,
    ) -> BoxFuture<'a, Result<ConnectedTransport, TransportError>> {
        Box::pin(async move {
            check_loopback(target);
            let mut c = self.0.connect(target).await?;
            c.stream = Box::new(Writer(c.stream, self.1.clone()));
            Ok(c)
        })
    }
}

impl AsyncRead for Writer {
    fn poll_read(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().0).poll_read(cx, buf)
    }
}

impl AsyncWrite for Writer {
    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().0).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().0).poll_shutdown(cx)
    }

    fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, bytes: &[u8]) -> Poll<io::Result<usize>> {
        let Writer(stream, gate) = self.get_mut();
        let mut gate = gate.lock();
        let body = decode_frame(bytes).ok().map(|msg| msg.body);
        match &body {
            // Hold an unrelated frame at its first byte. The reader stays live.
            Some(MessageBody::Ping(Ping {
                seq: u64::MAX,
                sent_at_ms: 0,
            })) => {
                if !gate.released {
                    gate.waiting = Some(cx.waker().clone());
                    return Poll::Pending;
                }
                // Only the stale-echo test adds a synthetic peer probe here.
                while !gate.prefix.is_empty() {
                    let n = std::task::ready!(Pin::new(&mut *stream).poll_write(cx, &gate.prefix))?;
                    if n == 0 {
                        return Poll::Ready(Err(io::ErrorKind::WriteZero.into()));
                    }
                    gate.prefix.drain(..n);
                }
            }
            Some(MessageBody::ClipboardUpdate(u)) => {
                if matches!(
                    u.text.as_str(),
                    "DP-private" | "DP-queued" | "DP-stale" | "DP-off"
                ) {
                    gate.forbidden.push(u.text.clone());
                }
                if u.text == "DP-committed" {
                    assert!(gate.enabled_before_copy);
                }
            }
            _ => {}
        }
        // Record a frame once on first progress, even if the writer was polled
        // repeatedly without accepting any bytes.
        let result = Pin::new(stream).poll_write(cx, bytes);
        if matches!(result, Poll::Ready(Ok(n)) if n > 0) {
            match body {
                Some(MessageBody::ClipboardToggle(t)) if t.enabled => gate.enabled_before_copy = true,
                Some(MessageBody::ClipboardUpdate(u)) => gate.started.push(u.text),
                Some(MessageBody::ClipboardPolicy { generation }) => gate.echoes.push(generation),
                _ => {}
            }
        }
        result
    }
}

fn run(case: fn(&mut Session<'_, Fixture>, &Arc<Mutex<Gate>>)) {
    isolate();
    let desktop = Arc::new(MockDesktopBackend::default());
    let (_dir, host, server, record, transport) = loopback_host(desktop.clone());
    let gate = Arc::new(Mutex::new(Gate::default()));
    let (client, events) = HostSessionClient::new(Arc::new(Observed(transport, gate.clone())));
    client.set_local_clipboard(true);
    let (ui, rx) = async_channel::unbounded();
    let (hold, acks) = async_channel::unbounded();
    let tx = ui.clone();
    let observe = gate.clone();
    shared_runtime().spawn(async move {
        while let Ok(event) = events.recv().await {
            match event {
                HostClientEvent::ClipboardAck(session_id, ack) => {
                    if hold.try_send(HeldAck { session_id, ack }).is_err() {
                        break;
                    }
                    continue;
                }
                HostClientEvent::Connected { ref welcome, .. } => {
                    let mut g = observe.lock();
                    assert!(g.welcome.is_none() && welcome.clipboard_enabled);
                    g.welcome = welcome.capabilities.clipboard_policy;
                }
                HostClientEvent::ClipboardPolicyChanged(_) => {
                    let mut g = observe.lock();
                    g.notices += 1;
                    g.policy_seen.notify_one();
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
            host,
            desktop,
            changes,
            acks,
            ui,
            trace: Default::default(),
        },
    };
    s.save(&record);
    s.connect(&record.host_id);
    assert_ne!(gate.lock().welcome.unwrap(), 0);
    case(&mut s, &gate);
    assert!(gate.lock().forbidden.is_empty());
    assert!(gate.lock().prefix.is_empty());
    assert!(!wire_log::since(0).iter().any(|(_, w)| matches!(w, Wire::End(_))));
    s.ctrl.update(s.app, |ctrl, _| ctrl.disconnect_host());
    shared_runtime().block_on(server.shutdown());
}

fn pause(s: &mut Session<'_, Fixture>, gate: &Mutex<Gate>) {
    s.ctrl.read_with(s.app, |ctrl, _| {
        ctrl.host_client.send(WireMessage::v1(MessageBody::Ping(Ping {
            seq: u64::MAX,
            sent_at_ms: 0,
        })))
    });
    s.until("writer at marker", |_| gate.lock().waiting.is_some());
}

fn release(gate: &Mutex<Gate>, prefix: Vec<u8>) {
    let mut g = gate.lock();
    g.prefix = prefix;
    g.released = true;
    g.waiting.take().unwrap().wake();
}

fn text(name: &str) -> WireMessage {
    WireMessage::v1(MessageBody::ClipboardUpdate(ClipboardUpdate {
        update_id: name.into(),
        text: name.into(),
        source_device_id: "fixture".into(),
        host_seq: None,
    }))
}

fn sent() -> Vec<(String, String)> {
    wire_log::since(0)
        .into_iter()
        .filter_map(|(_, w)| match w {
            Wire::Copy { name, id } => Some((name, id)),
            _ => None,
        })
        .collect()
}

fn rejected(s: &mut Session<'_, Fixture>, id: &str) -> HeldAck {
    let acks = s.host.acks.clone();
    s.until("Host rejected this ID", |_| !acks.is_empty());
    let answer = acks.try_recv().unwrap();
    assert!(
        s.ctrl
            .read_with(s.app, |c, _| c.host_client.is_current_session(answer.session_id))
    );
    assert_eq!(answer.ack.update_id, id);
    assert!(!answer.ack.applied);
    assert_eq!(answer.ack.host_seq, 0);
    assert_eq!(answer.ack.reason.as_deref(), Some("clipboard_sync_disabled"));
    s.host.deliver(&answer);
    s.app.run_until_parked();
    assert!(s.host.ui.is_empty() && !s.waiting());
    assert_eq!(s.host.desktop.get_clipboard_text().unwrap(), None);
    assert!(s.host.keys(KeyCode::KeyV).is_empty());
    assert!(
        !wire_log::since(0)
            .iter()
            .any(|(_, w)| matches!(w, Wire::Key(KeyCode::KeyV, _)))
    );
    s.host.quiet();
    answer
}

#[test]
fn submitted_text_is_refused_after_global_withdrawal() {
    run(|s, gate| {
        let host = s.host.host.clone();
        let rt = shared_runtime();
        let state = rt.block_on(host.state.lock());
        assert!(!state.clipboard_blocked);
        let old = s.ctrl.read_with(s.app, |c, _| c.access.grant.clone().unwrap());
        // Queue the switch first on the FIFO state mutex. It cannot take effect
        // until the actual QUIC writer has finished the frame.
        let mut close = std::pin::pin!(host.set_clipboard_allowed(false));
        assert!(
            close
                .as_mut()
                .poll(&mut Context::from_waker(Waker::noop()))
                .is_pending()
        );
        // An idempotent toggle ahead of the copy in the clipboard FIFO
        // needs this same lock. The Host cannot dispatch the next message
        // until it has processed the toggle, behind the queued withdrawal.
        gate.lock().enabled_before_copy = false;
        s.ctrl.read_with(s.app, |c, _| {
            c.host_client
                .send(WireMessage::v1(MessageBody::ClipboardToggle(ClipboardToggle {
                    enabled: true,
                })))
        });
        s.start_copy("DP-committed");
        let id = s.ctrl.read_with(s.app, |c, _| {
            c.clipboard_controller.pending_update_id().unwrap().to_owned()
        });
        s.until("whole frame submitted", |_| !sent().is_empty());
        assert_eq!(sent(), [("DP-committed".into(), id.clone())]);
        assert!(old.is_live() && s.waiting());
        s.host.quiet();
        drop(state);
        rt.block_on(close).unwrap();
        assert!(host.store.load_state().unwrap().clipboard_blocked);
        s.until("withdrawal", |c| {
            !c.access.lease.permitted() && !c.clipboard_controller.unconfirmed()
        });
        assert!(!old.is_live());
        assert!(!s.ctrl.read_with(s.app, |c, _| {
            c.host_client.send_clipboard_text(&old, text("DP-off"))
        }));
        let failed = rejected(s, &id);

        // Let the Host see a stale echo and a distinct probe before the
        // client's correct echo. Neither passes through the client's queue.
        pause(s, gate);
        let generation = gate.lock().welcome.unwrap();
        s.host.switch(true);
        s.until("new local grant", |c| c.access.lease.permitted());
        assert!(!host.store.load_state().unwrap().clipboard_blocked);
        let mut prefix = encode_frame(&WireMessage::v1(MessageBody::ClipboardPolicy { generation })).unwrap();
        prefix.extend(encode_frame(&text("DP-stale-probe")).unwrap());
        release(gate, prefix);
        rejected(s, "DP-stale-probe");
        let fresh = s.acknowledged("DP-current", Some(&failed));
        assert_eq!(
            sent(),
            [
                ("DP-committed".into(), id),
                ("DP-current".into(), fresh.ack.update_id)
            ]
        );
        let g = gate.lock();
        assert_eq!(g.notices, 2);
        assert!(matches!(&g.echoes[..], [0, next] if *next != 0 && *next != generation));
        assert_eq!(g.started, ["DP-committed", "DP-current"]);
    });
}

#[test]
fn one_new_generation_retires_queued_and_unseen_text() {
    run(|s, gate| {
        pause(s, gate);
        let (client, old) = s.ctrl.read_with(s.app, |c, _| {
            (c.host_client.clone(), c.access.grant.clone().unwrap())
        });
        assert!(client.send_clipboard_text(&old, text("DP-queued")));
        let first = gate.lock().welcome.unwrap();
        let host = s.host.host.clone();
        // Like a second settings process: two durable changes between reads
        // of the serving runtime. No listener or session for this writer.
        let rt = shared_runtime();
        let locked = rt.block_on(host.state.lock());
        let store = HostStore::new(host.store.dir()).unwrap();
        let state = store.load_state().unwrap();
        let mut writer = HostRuntime::new(store, state, Arc::new(MockDesktopBackend::default()), false, None);
        writer.video_stream_provider = None;
        writer.audio_stream_provider = None;
        writer.scene_source = None;
        writer.gamepad_source = None;
        rt.block_on(writer.set_clipboard_allowed(false)).unwrap();
        assert!(host.store.load_state().unwrap().clipboard_blocked);
        s.put("DP-private"); // The UI has not polled this copy yet.
        rt.block_on(writer.set_clipboard_allowed(true)).unwrap();
        let saved = host.store.load_state().unwrap();
        assert!(!saved.clipboard_blocked && saved.clipboard_revision != locked.clipboard_revision);
        assert!(old.is_live() && gate.lock().notices == 0);
        drop(locked);
        // Adopt the saved revision through the public settings path.
        let notice = gate.lock().policy_seen.clone();
        s.host.switch(true);
        // Keep the UI idle until the reader has retired the old grant. No
        // tick can move the unseen copy into the queue behind the marker.
        rt.block_on(async {
            tokio::time::timeout(Duration::from_secs(5), notice.notified())
                .await
                .unwrap();
        });
        assert!(!old.is_live());
        s.until("one replacement grant", |c| {
            !old.is_live()
                && c.access.lease.permitted()
                && c.access.grant.as_ref().is_some_and(|g| g.is_live())
        });
        assert!(!client.send_clipboard_text(&old, text("DP-stale")));
        release(gate, Vec::new());
        s.until("new policy echoed", |_| !gate.lock().echoes.is_empty());
        assert!(sent().is_empty() && gate.lock().started.is_empty());
        s.host.quiet();
        assert_eq!(s.host.desktop.get_clipboard_text().unwrap(), None);
        let fresh = s.acknowledged("DP-first", None);
        let newer = s.acknowledged("DP-newer", Some(&fresh));
        assert_eq!(
            sent(),
            [
                ("DP-first".into(), fresh.ack.update_id),
                ("DP-newer".into(), newer.ack.update_id)
            ]
        );
        let g = gate.lock();
        assert_eq!(g.notices, 1);
        assert_eq!(g.echoes, [saved.clipboard_revision.wrapping_add(1).max(1)]);
        assert_ne!(g.echoes[0], first);
        assert_eq!(g.started, ["DP-first", "DP-newer"]);
    });
}
