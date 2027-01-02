//! Exercise the real Host without a listener. Keep wire delivery, the
//! client's arrival stamp and the UI's eventual write separately observable.
use super::*;
use deskpane_host::{
    config::{HostStore, PairedClient},
    desktop::{DesktopBackend, mock::MockDesktopBackend},
    service_clipboard::ServiceClipboard,
    session::{HostRuntime, handle_connection},
};
use deskpane_protocol::{Capabilities, ClipboardToggle, Hello, Ping, read_message, write_message};
use std::{future::Future, pin::Pin, sync::Arc, task::{Context, Waker}};
use tokio::io::DuplexStream;

struct Visit {
    session: Pin<Box<dyn Future<Output = ()>>>,
    peer: DuplexStream,
    host: Arc<HostRuntime>,
    desktop: Arc<MockDesktopBackend>,
    marker: u64,
    _dir: tempfile::TempDir,
}

impl Visit {
    async fn open(caps: Capabilities, relay: bool) -> Self {
        Self::with_control(caps, relay, true).await
    }

    async fn with_control(caps: Capabilities, relay: bool, enabled: bool) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let store = HostStore::new(dir.path()).unwrap();
        let mut state = store.load_state().unwrap();
        state.control_enabled = enabled;
        state.paired_clients.push(PairedClient {
            kind: Default::default(),
            client_id: "client".into(), client_name: "client".into(), auth_token: "fixture".into(),
            clipboard_enabled: true, file_transfer_enabled: false, gamepad_enabled: false,
            gamepad_revision: 0, terminal_enabled: false, paired_at_unix: 1,
        });
        store.save_state(&state).unwrap();
        let desktop = Arc::new(MockDesktopBackend::default());
        let mut host = HostRuntime::new(store, state, desktop.clone(), None);
        host.video_stream_provider = None;
        host.audio_stream_provider = None;
        host.scene_source = None;
        host.gamepad_source = None;
        if relay {
            host.service_clipboard = Some(ServiceClipboard::new(true, || true));
        }
        let host = Arc::new(host);
        let (peer, server) = tokio::io::duplex(64 * 1024);
        let mut visit = Self {
            session: Box::pin(tokio::task::unconstrained(handle_connection(server, host.clone()))),
            peer, host, desktop, marker: 0, _dir: dir,
        };
        let messages = visit.exchange([MessageBody::Hello(Hello {
            client_id: "client".into(), client_name: "client".into(), auth_token: "fixture".into(),
            capabilities: caps.clone(), session: None,
        })]).await;
        let [MessageBody::Welcome(welcome), rest @ ..] = &messages[..] else { panic!("{messages:?}") };
        // This desktop reserves the vacant slot even during a Host pause.
        if !enabled && caps.control_state {
            assert_eq!(rest, [MessageBody::ControlState(ControlState {
                active: false, reason: "host_paused".into(), text_control_epoch: None,
            })]);
        } else {
            assert!(rest.is_empty(), "unexpected messages after Welcome: {rest:?}");
        }
        assert!(welcome.clipboard_enabled);
        assert_eq!(welcome.control_enabled, enabled);
        assert_eq!(welcome.capabilities.text_control_epoch,
            caps.text_control_epoch.map(|_| if enabled { 1 } else { 0 }));
        assert_eq!(welcome.capabilities.clipboard_policy, caps.clipboard_policy.map(|_| 1));
        visit
    }

    // Only the test polls the server. With the mock desktop, no other readers,
    // spare duplex capacity and no cooperative yield, it consumes all ready
    // notifications before parking. A Ping alone could race a ready copy.
    fn pump(&mut self) {
        assert!(self.session.as_mut().poll(&mut Context::from_waker(Waker::noop())).is_pending());
    }

    // Opening the desktop or saving a toggle may still need the Host's disk worker.
    async fn next(&mut self) -> MessageBody {
        tokio::select! {
            result = read_message(&mut self.peer) => result.unwrap().unwrap().body,
            _ = &mut self.session => panic!("Host closed during exchange {}", self.marker),
        }
    }

    async fn exchange(&mut self, frames: impl IntoIterator<Item = MessageBody>) -> Vec<MessageBody> {
        for body in frames {
            write_message(&mut self.peer, &WireMessage::v1(body)).await.unwrap();
        }
        self.pump();
        self.marker += 1;
        write_message(&mut self.peer, &WireMessage::v1(MessageBody::Ping(Ping {
            seq: self.marker, sent_at_ms: 0,
        }))).await.unwrap();
        self.pump();
        let mut seen = Vec::new();
        loop {
            match self.next().await {
                MessageBody::Pong(p) if p.seq == self.marker => return seen,
                other => seen.push(other),
            }
        }
    }

    async fn quiet(&mut self, frames: impl IntoIterator<Item = MessageBody>) {
        let seen = self.exchange(frames).await;
        assert!(seen.is_empty(), "unexpected wire traffic: {seen:?}");
    }

    async fn reopen(&mut self) {
        self.quiet([toggle(true)]).await;
        crate::ui::controller::tests::wait_for_clipboard_grant(&self.host, &mut self.session).await;
        // Let the session subscribe to new copies before making the next one.
        self.quiet([]).await;
    }

    async fn upload(&mut self, text: &str, applied: bool, seq: u64) {
        let before = self.desktop.get_clipboard_text().unwrap();
        assert_ne!(before.as_deref(), Some(text), "a write must be observable");
        let update_id = format!("probe-{}", self.marker);
        let mut seen = self.exchange([MessageBody::ClipboardUpdate(ClipboardUpdate {
            source_device_id: "client".into(), text: text.into(), update_id: update_id.clone(), host_seq: None,
        })]).await;
        // A copy deferred behind a toggle can be acknowledged after Pong.
        // Wait for that original reply and fence it without resending the copy.
        if seen.is_empty() {
            seen.push(self.next().await);
            seen.extend(self.exchange([]).await);
        }
        assert_eq!(seen, [MessageBody::ClipboardAck(ClipboardAck {
            update_id, host_seq: seq, applied,
            reason: (!applied).then(|| "clipboard_sync_disabled".into()),
        })]);
        assert_eq!(self.desktop.get_clipboard_text().unwrap(),
            if applied { Some(text.into()) } else { before });
    }

    async fn download(&mut self, name: &str, seq: u64) -> MessageBody {
        self.desktop.simulate_local_clipboard_copy(name);
        let mut seen = self.exchange([]).await;
        assert!(matches!(&seen[..], [MessageBody::ClipboardUpdate(u)]
            if u.text == name && u.host_seq == Some(seq)), "{seen:?}");
        seen.pop().unwrap()
    }
}

// The board receives the text. The ACK identifies the particular wire update,
// including when the Host sends the same text again under a new grant.
fn expect_applied(ui: &mut Ui, frame: MessageBody) {
    let MessageBody::ClipboardUpdate(update) = &frame else { panic!("{frame:?}") };
    let seq = update.host_seq.unwrap();
    ui.client.memory_receive(frame.clone());
    ui.drain();
    assert_eq!(std::mem::take(&mut ui.board.writes), [update.text.as_str()]);
    assert_eq!(ui.client.memory_sent(), [MessageBody::ClipboardAck(ClipboardAck {
        update_id: update.update_id.clone(), host_seq: seq, applied: true, reason: None,
    })]);
    assert_eq!(ui.clip.last_confirmed_host_seq, seq);
}

fn control(active: bool) -> MessageBody {
    MessageBody::ControlState(ControlState { text_control_epoch: None, active, reason: "user_toggle".into() })
}

fn toggle(enabled: bool) -> MessageBody {
    MessageBody::ClipboardToggle(ClipboardToggle { enabled })
}

async fn direct() {
    let mut v = Visit::open(Capabilities {
        control_state: true, clipboard_policy: Some(0), ..Default::default()
    }, false).await;
    let mut ui = Ui::connected(Some(1));
    ui.signal(true);
    v.desktop.simulate_local_clipboard_copy("before declaration");
    v.quiet([]).await;
    v.upload("unconfirmed", false, 0).await;
    ui.local(false);
    v.quiet(ui.client.memory_sent()).await;
    v.quiet([toggle(true), MessageBody::ClipboardPolicy { generation: 1 }]).await;
    v.desktop.simulate_local_clipboard_copy("watching");
    v.quiet([]).await;
    v.upload("watching upload", false, 0).await;

    ui.local(true);
    v.quiet(ui.client.memory_sent()).await;
    v.upload("controlled", true, 1).await;
    expect_applied(&mut ui, v.download("first", 2).await);

    // Leave an already delivered frame in the UI backlog, and a local
    // update in the transport queue. Neither belongs to the later grant.
    let old = v.download("repeat", 3).await;
    ui.client.memory_receive(old);
    let grant = ui.state.grant.clone().unwrap();
    ui.board.count += 1;
    let Some(crate::model::clipboard::News::Text(Ok(msg))) = ui.clip.poll(&mut ui.board)
        else { panic!() };
    assert!(ui.client.send_clipboard_text(&grant, msg));
    ui.local(false);
    assert!(!grant.is_live());
    let pause = ui.client.memory_sent();
    assert_eq!(pause, [control(false)]);
    v.quiet(pause).await;
    v.desktop.simulate_local_clipboard_copy("private");
    v.quiet([]).await;
    v.upload("refused", false, 3).await;
    let saved = v.host.store.load_state().unwrap();
    assert!(!saved.clipboard_blocked && saved.paired_clients[0].clipboard_enabled);

    // This notification remains queued until the server sees the resume.
    v.desktop.simulate_local_clipboard_copy("queued while watching");
    ui.board.count += 1;
    ui.local(true);
    v.quiet(ui.client.memory_sent()).await;
    ui.drain();
    ui.expect(&[]);
    assert!(ui.clip.poll(&mut ui.board).is_none());
    expect_applied(&mut ui, v.download("repeat", 4).await);
    v.quiet([toggle(false), control(false), control(true)]).await;
    v.desktop.simulate_local_clipboard_copy("device off");
    v.quiet([]).await;
    v.upload("device off upload", false, 4).await;
    v.reopen().await;
    v.host.set_clipboard_allowed(false).await.unwrap();
    assert_eq!(v.exchange([]).await, [MessageBody::ClipboardPolicy { generation: 0 }]);
    v.quiet([control(false), control(true)]).await;
    v.desktop.simulate_local_clipboard_copy("global off");
    v.quiet([]).await;
    v.upload("global off upload", false, 4).await;
    v.host.set_clipboard_allowed(true).await.unwrap();
    assert_eq!(v.exchange([]).await, [MessageBody::ClipboardPolicy { generation: 2 }]);
    v.quiet([MessageBody::ClipboardPolicy { generation: 1 }]).await;
    v.upload("stale echo", false, 4).await;
    v.download("before echo", 5).await;
    v.quiet([MessageBody::ClipboardPolicy { generation: 2 }]).await;
    v.upload("current", true, 6).await;
    assert!(v.desktop.recorded_inputs().is_empty());
}

async fn sources() {
    let mut legacy = Visit::open(Capabilities::default(), false).await;
    legacy.upload("legacy", true, 1).await;
    legacy.quiet([control(false)]).await;
    legacy.upload("explicit pause", false, 1).await;

    let mut v = Visit::open(Capabilities { desktop_input: true, ..Default::default() }, true).await;
    let host = v.host.clone();
    let relay = host.service_clipboard.as_ref().unwrap();
    assert_eq!(relay.generation(), 0);
    v.quiet([control(false), toggle(true)]).await;
    assert_eq!(relay.generation(), 0);
    v.quiet([control(true)]).await;
    let old = relay.generation();
    assert_ne!(old, 0);
    v.quiet([control(false)]).await;
    assert_eq!(relay.generation(), 0);
    relay.publish(old, "watching".into());
    v.upload("no helper handoff", false, 0).await;
    assert!(relay.take_write().is_none());
    v.quiet([control(true), control(false), control(true)]).await;
    let new = relay.generation();
    assert_ne!(new, 0);
    assert_ne!(new, old);
    relay.publish(old, "late".into());
    relay.publish(new, "first".into());
    relay.publish(new, "first".into());
    let seen = v.exchange([]).await;
    assert!(matches!(&seen[..], [MessageBody::ClipboardUpdate(u)]
        if u.text == "first" && u.host_seq == Some(1)), "{seen:?}");
}

#[tokio::test]
async fn text_requires_control_in_both_directions() {
    NativeBridge::isolate_test_process();
    assert!(deskpane_iroh::loopback_only() && !NativeBridge::clipboard_supported());
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        direct().await;
        sources().await;
    }).await.unwrap();
}

#[test]
fn waiting_for_a_picture_does_not_authorize_backlogged_text() {
    NativeBridge::isolate_test_process();
    for policy in [None, Some(1)] {
        let mut ui = Ui::connected(policy);
        ui.local(true);
        ui.receive("awaiting", 1);
        ui.signal(true);
        assert_eq!(ui.client.memory_sent(), [
            MessageBody::ControlState(ControlState { text_control_epoch: None, active: false, reason: "awaiting_picture".into() }),
            MessageBody::ControlState(ControlState { text_control_epoch: None, active: true, reason: "ready".into() }),
        ]);
        ui.drain();
        ui.expect(&[]);
        expect_applied(&mut ui, MessageBody::ClipboardUpdate(ClipboardUpdate {
            source_device_id: "host".into(), update_id: "host-2".into(), text: "first".into(), host_seq: Some(2),
        }));
        let old = ui.copy();
        ui.ack(old.clone(), 3);
        ui.local(false);
        ui.local(true);
        ui.drain();
        ui.expect(&[]);
        assert_eq!(ui.clip.last_confirmed_host_seq, 2);
        let new = ui.copy();
        assert_ne!(new, old);
        ui.ack(old, 3);
        ui.drain();
        assert_eq!(ui.clip.pending_update_id(), Some(new.as_str()));
        assert_eq!(ui.clip.last_confirmed_host_seq, 2);
        ui.ack(new, 3);
        ui.drain();
        assert_eq!(ui.clip.last_confirmed_host_seq, 3);
        assert!(!ui.clip.unconfirmed());
    }
}

#[tokio::test]
async fn only_non_reporting_peers_retain_implicit_text_control() {
    NativeBridge::isolate_test_process();
    assert!(deskpane_iroh::loopback_only() && !NativeBridge::clipboard_supported());
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        for caps in [
            Capabilities { control_state: true, ..Default::default() },
            Capabilities { desktop_input: true, ..Default::default() },
            Capabilities::default(),
        ] {
            let legacy = !caps.control_state && !caps.desktop_input;
            // desktop_input alone does not opt in to an initial pause notice.
            drop(Visit::with_control(caps.clone(), false, false).await);
            let mut v = Visit::open(caps.clone(), false).await;
            let waiting = || MessageBody::ControlState(ControlState {
                text_control_epoch: None,
                active: false, reason: "awaiting_picture".into(),
            });
            if !legacy {
                v.quiet([waiting()]).await;
                v.upload("before first picture", false, 0).await;
                v.quiet([control(true)]).await;
            }
            v.download("before pause", 1).await;
            for enabled in [false, true] {
                v.host.set_control_enabled(enabled).await.unwrap();
                let seen = v.exchange([]).await;
                assert!(matches!(&seen[..], [MessageBody::ControlState(s)] if s.active == enabled));
                if !enabled && !legacy {
                    // An activation received while revoked cannot pre-authorize a resume.
                    v.quiet([control(true)]).await;
                }
            }
            if !legacy {
                v.upload("permission only", false, 1).await;
                v.quiet([waiting(), waiting()]).await;
                v.desktop.simulate_local_clipboard_copy("still waiting");
                v.quiet([]).await;
                v.upload("still waiting upload", false, 1).await;
                v.quiet([control(true)]).await;
            }
            v.desktop.simulate_local_clipboard_copy("mixed version after pause");
            v.quiet([]).await;
            v.upload("mixed version upload", false, 1).await;
            drop(v);
            let mut again = Visit::open(caps, false).await;
            if !legacy { again.quiet([control(true)]).await; }
            again.download("fresh after reconnect", 1).await;
            again.upload("fresh upload", true, 2).await;

            // Negotiation restores the old same-stream positive case.
            let mut modern = Visit::open(Capabilities {
                control_state: true, clipboard_policy: Some(0), text_control_epoch: Some(0),
                ..Default::default()
            }, false).await;
            let active = |n| MessageBody::ControlState(ControlState {
                active: true, reason: "ready".into(), text_control_epoch: Some(n),
            });
            modern.quiet([active(1)]).await;
            modern.download("before pause", 1).await;
            for enabled in [false, true] {
                modern.host.set_control_enabled(enabled).await.unwrap();
                assert!(matches!(&modern.exchange([]).await[..], [MessageBody::ControlState(s)]
                    if s.active == enabled && s.text_control_epoch == Some(if enabled { 2 } else { 0 })));
            }
            modern.quiet([active(2)]).await;
            modern.download("fresh after pause", 2).await;
            modern.upload("fresh upload", true, 3).await;
        }
    }).await.unwrap();
}

#[tokio::test]
async fn only_current_visible_control_reopens_text_after_an_initial_pause() {
    NativeBridge::isolate_test_process();
    assert!(deskpane_iroh::loopback_only() && !NativeBridge::clipboard_supported());
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        for modern in [false, true] {
            let mut v = Visit::with_control(Capabilities {
                control_state: true, clipboard_policy: Some(0), text_control_epoch: modern.then_some(0),
                ..Default::default()
            }, false, false).await;
            let active = |epoch| MessageBody::ControlState(ControlState {
                text_control_epoch: epoch, active: true, reason: "user_toggle".into(),
            });
            v.quiet([active(Some(1))]).await;
            v.host.set_control_enabled(true).await.unwrap();
            assert!(matches!(&v.exchange([]).await[..], [MessageBody::ControlState(s)]
                if s.active && s.text_control_epoch == modern.then_some(1)));
            for epoch in [None, Some(0), Some(2), Some(u64::MAX)] {
                v.quiet([active(epoch), MessageBody::ClipboardPolicy { generation: 1 }]).await;
                v.desktop.simulate_local_clipboard_copy(&format!("unconfirmed {epoch:?}"));
                v.quiet([]).await;
                v.upload("unconfirmed upload", false, 0).await;
            }
            v.quiet([active(Some(1)), active(Some(1))]).await;
            if !modern {
                v.desktop.simulate_local_clipboard_copy("locked until reconnect");
                v.quiet([]).await;
                v.upload("no upgrade by unsolicited stamp", false, 0).await;
                continue;
            }
            v.download("same copy", 1).await;
            v.quiet([active(Some(1))]).await;
            v.desktop.simulate_local_clipboard_copy("same copy");
            v.quiet([]).await;
            v.upload("after duplicate confirmation", true, 2).await;
            v.quiet([toggle(false)]).await;
            v.desktop.simulate_local_clipboard_copy("device private");
            v.quiet([]).await;
            v.reopen().await;
            v.download("after device", 3).await;
            v.host.set_clipboard_allowed(false).await.unwrap();
            assert_eq!(v.exchange([]).await, [MessageBody::ClipboardPolicy { generation: 0 }]);
            v.desktop.simulate_local_clipboard_copy("policy private");
            v.quiet([]).await;
            v.host.set_clipboard_allowed(true).await.unwrap();
            assert_eq!(v.exchange([]).await, [MessageBody::ClipboardPolicy { generation: 2 }]);
            v.download("before policy echo", 4).await;
            v.upload("before policy echo upload", false, 4).await;
            v.quiet([MessageBody::ClipboardPolicy { generation: 2 }]).await;
            v.upload("after policy echo", true, 5).await;
        }
    }).await.unwrap();
}
