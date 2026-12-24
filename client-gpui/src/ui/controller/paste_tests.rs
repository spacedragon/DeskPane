//! Drives the real controller through the entry points for keys and Host
//! messages, and reads what reaches the wire. Runs in a child process with an
//! empty profile. The clipboard is a stand-in.
use super::*;
use crate::transport::client::shutdown::{Pipe, connect};
use core::prelude::v1::test; // not the one of gpui
use deskpane_protocol::{ClipboardAck, InputEvent, KeyCode, read_message};
use gpui_kit::{Entity, TestAppContext};
use std::process::Command;
use tokio::io::AsyncReadExt;

const CHILD: &str = "DESKPANE_TEST_PASTE_CHILD";

#[derive(Clone)]
struct Fake(Arc<parking_lot::Mutex<(Option<i64>, i64, ClipboardText)>>);

impl Fake {
    fn set(&self, pending: Option<i64>, count: i64, text: ClipboardText) {
        *self.0.lock() = (pending, count, text);
    }
    fn copy(&self, count: i64, text: &str) {
        self.set(None, count, ClipboardText::Text(text.into()));
    }
}

impl LocalClipboard for Fake {
    fn pending(&mut self) -> Option<i64> {
        self.0.lock().0
    }
    fn change_count(&mut self) -> i64 {
        self.0.lock().1
    }
    fn read_text(&mut self) -> ClipboardText {
        self.0.lock().2.clone()
    }
}

struct Session<'a> {
    app: &'a mut TestAppContext,
    ctrl: Entity<AppController>,
    clipboard: Fake,
    peer: tokio::io::DuplexStream,
    events: Receiver<HostClientEvent>,
    updates: Vec<(String, String)>,
    /// Bytes already taken from `peer`.
    begun: Vec<u8>,
}

impl<'a> Session<'a> {
    /// A session with control. The user copied "A" and pasted it.
    fn waiting(app: &'a mut TestAppContext) -> Self {
        let (tx, peers) = async_channel::unbounded();
        let (client, events) = HostSessionClient::new(Arc::new(Pipe(tx)));
        let peer = crate::transport::client::shared_runtime()
            .block_on(connect(&client, &peers, "host", true));
        let clipboard = Fake(Arc::new(parking_lot::Mutex::new((
            None,
            0,
            ClipboardText::None,
        ))));
        let ctrl = app.new(|cx| AppController::new(None, None, cx));
        ctrl.update(app, |ctrl, _| {
            ctrl.host_client = Arc::new(client);
            ctrl.local_clipboard = Box::new(clipboard.clone());
            ctrl.input_since = Instant::now();
        });
        let mut session = Self {
            app,
            ctrl,
            clipboard,
            peer,
            events,
            updates: Vec::new(),
            begun: Vec::new(),
        };
        session.connect();
        session.clipboard.copy(1, "A");
        session.shortcut();
        assert_eq!(session.pasted(), 0);
        assert_eq!(session.texts(), ["A"]);
        session
    }

    fn connect(&mut self) {
        self.ctrl.update(self.app, |ctrl, _| {
            ctrl.lifecycle.host_link = HostLink::Connected {
                quality: Default::default(),
                transport: TransportKind::Lan,
            };
            ctrl.desktop_access.input = true;
            ctrl.host_control_enabled = true;
            ctrl.clipboard_controller
                .set_session_connected(true, true, 0);
            ctrl.input_controller.set_host_state(true, true);
            ctrl.input_controller.set_video_signal_active(true);
            ctrl.input_controller.set_user_control_enabled(true);
            ctrl.input_controller.set_window_focused(true);
            ctrl.sync_clipboard_access();
        });
    }

    /// Ctrl+V, pressed and let go, as the platform reports it.
    fn shortcut(&mut self) {
        for (key, pressed) in [
            (KeyCode::ControlLeft, true),
            (KeyCode::KeyV, true),
            (KeyCode::KeyV, false),
            (KeyCode::ControlLeft, false),
        ] {
            let key = crate::bridge::RawKeyEvent {
                captured: Instant::now(),
                key,
                pressed,
                is_repeat: false,
                modifier_bits: 0,
            };
            self.ctrl.update(self.app, |ctrl, cx| {
                ctrl.handle_bridge_event(BridgeEvent::RawKey(key), cx)
            });
        }
    }

    /// The Host confirms the copy that was sent as number `index`.
    fn confirm(&mut self, index: usize) {
        let ack = ClipboardAck {
            update_id: self.updates[index].0.clone(),
            host_seq: index as u64 + 1,
            applied: true,
            reason: None,
        };
        self.ctrl.update(self.app, |ctrl, cx| {
            ctrl.handle_host_event(HostClientEvent::ClipboardAck(ack), cx);
        });
    }

    fn tick(&mut self) {
        self.ctrl
            .update(self.app, |ctrl, _| ctrl.on_periodic_tick(1));
    }

    /// Reads everything sent so far. Returns how often V was pressed.
    fn pasted(&mut self) -> usize {
        // Lowest priority, so nothing sent earlier follows it.
        let marker = ClipboardAck {
            update_id: "marker".into(),
            host_seq: 0,
            applied: true,
            reason: None,
        };
        self.ctrl.read_with(self.app, |ctrl, _| {
            ctrl.host_client
                .send(WireMessage::v1(MessageBody::ClipboardAck(marker)));
        });
        let mut presses = 0;
        loop {
            let runtime = crate::transport::client::shared_runtime();
            let begun = std::mem::take(&mut self.begun);
            let mut peer = begun.chain(&mut self.peer);
            let message = runtime.block_on(async {
                let read = tokio::time::timeout(Duration::from_secs(5), read_message(&mut peer));
                read.await.unwrap().unwrap().unwrap()
            });
            match message.body {
                MessageBody::ClipboardAck(ack) if ack.update_id == "marker" => return presses,
                MessageBody::ClipboardUpdate(update) => {
                    self.updates.push((update.update_id, update.text))
                }
                MessageBody::InputEvent(event) => {
                    let paste = InputEvent::Key {
                        key: KeyCode::KeyV,
                        pressed: true,
                        repeat: false,
                    };
                    presses += usize::from(event.event == paste);
                }
                _ => (),
            }
        }
    }

    fn texts(&self) -> Vec<&str> {
        self.updates.iter().map(|(_, text)| text.as_str()).collect()
    }

    /// Nothing that follows brings the old shortcut back, but a new one works.
    #[track_caller]
    fn over(&mut self, count: i64) {
        let from = std::panic::Location::caller().line();
        self.tick();
        assert_eq!(self.pasted(), 0, "line {from}");
        self.clipboard.copy(count, "B");
        self.tick();
        assert_eq!(self.pasted(), 0, "line {from}");
        assert_eq!(self.texts().last(), Some(&"B"));
        self.confirm(self.updates.len() - 1);
        self.tick();
        assert_eq!(
            self.pasted(),
            0,
            "the old shortcut was not for B, line {from}"
        );
        self.shortcut();
        assert_eq!(self.pasted(), 1, "line {from}");
    }
}

#[test]
fn confirmations_reach_the_controller_before_the_next_poll() {
    let profile = tempfile::tempdir().unwrap();
    let output = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "ui::controller::paste_tests::child",
            "--ignored",
            "--nocapture",
        ])
        .env(CHILD, "1")
        .env(crate::platform::PROFILE_VAR, profile.path())
        .env("DESKPANE_LOOPBACK_ONLY", "1")
        .env(
            "DESKPANE_PASTEBOARD",
            format!("com.deskpane.test.paste.{}", std::process::id()),
        )
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&output.stdout) + String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success() && text.contains("1 passed"),
        "{text}"
    );
}

#[test]
#[ignore = "started by confirmations_reach_the_controller_before_the_next_poll"]
fn child() {
    if std::env::var_os(CHILD).is_none() {
        return;
    }
    let mut app = TestAppContext::single();
    app.update(gpui_kit::init);

    // Nothing changed: one paste, however often the Host answers.
    let mut session = Session::waiting(&mut app);
    session.confirm(0);
    assert_eq!(session.pasted(), 1);
    session.confirm(0);
    session.tick();
    assert_eq!(session.pasted(), 0);

    // B exists, but the change count has not moved.
    let mut session = Session::waiting(&mut app);
    session
        .clipboard
        .set(Some(2), 1, ClipboardText::Text("A".into()));
    session.confirm(0);
    session.over(2);

    // B is complete, busy or too large.
    for text in [
        ClipboardText::Text("B".into()),
        ClipboardText::Busy,
        ClipboardText::TooLarge,
    ] {
        let mut session = Session::waiting(&mut app);
        session.clipboard.set(None, 2, text);
        session.confirm(0);
        session.over(3);
    }

    // The Host withdraws control and gives it again.
    let mut session = Session::waiting(&mut app);
    for active in [false, true] {
        let state = deskpane_protocol::ControlState {
            active,
            reason: "test".into(),
        };
        session.ctrl.update(session.app, |ctrl, cx| {
            ctrl.handle_host_event(HostClientEvent::ControlStateChanged(state), cx);
        });
    }
    session.confirm(0);
    session.over(2);

    // The window loses focus for a moment.
    let mut session = Session::waiting(&mut app);
    for focused in [false, true] {
        session.ctrl.update(session.app, |ctrl, _| {
            ctrl.set_session_window_focused(focused)
        });
    }
    session.confirm(0);
    session.over(2);

    // The confirmation belongs to the session before this one.
    let mut session = Session::waiting(&mut app);
    session
        .ctrl
        .update(session.app, |ctrl, _| ctrl.clear_desktop_access());
    session.connect();
    session.confirm(0);
    session.over(2);

    access_ends_with_control(&mut app);
    the_host_ends_control_before_the_news_arrives(&mut app);
    a_copy_right_after_access_returned_is_news(&mut app);
    copies_without_text(&mut app);
    late_answers_that_sync_is_off(&mut app);
}

impl Session<'_> {
    fn host_says(&mut self, event: HostClientEvent) {
        self.ctrl.update(self.app, |ctrl, cx| ctrl.handle_host_event(event, cx));
    }

    fn picture(&mut self, active: bool) {
        self.ctrl.update(self.app, |ctrl, _| {
            if active {
                let msgs = ctrl.input_controller.set_video_signal_active(true);
                ctrl.send_control(msgs);
                ctrl.sync_native_control_hooks();
            } else {
                ctrl.pause_network_input();
            }
        });
    }

    /// Waits until the next message has begun to leave.
    fn begins_to_send(&mut self) {
        let mut first = [0];
        crate::transport::client::shared_runtime().block_on(async {
            let read = tokio::time::timeout(
                Duration::from_secs(5),
                self.peer.read_exact(&mut first),
            );
            read.await.unwrap().unwrap();
        });
        self.begun.extend(first);
    }

    /// The Host sends this. Returns what the controller has yet to handle.
    fn network_hears(&mut self, active: bool, reason: &str) -> HostClientEvent {
        let state = deskpane_protocol::ControlState { active, reason: reason.into() };
        let message = WireMessage::v1(MessageBody::ControlState(state.clone()));
        crate::transport::client::shared_runtime().block_on(async {
            deskpane_protocol::write_message(&mut self.peer, &message).await.unwrap();
        });
        loop {
            if let HostClientEvent::ControlStateChanged(news) = self.events.recv_blocking().unwrap() {
                assert_eq!(news, state);
                return HostClientEvent::ControlStateChanged(news);
            }
        }
    }

    fn host_control(&mut self, active: bool, reason: &str) {
        let news = self.network_hears(active, reason);
        self.host_says(news);
    }

    /// The user turns clipboard sync on or off.
    fn sync(&mut self, enabled: bool) {
        self.ctrl.update(self.app, |ctrl, _| {
            ctrl.desktop_access.clipboard = true;
            ctrl.lifecycle.active_host_id = Some("host".into());
            ctrl.store_data.hosts = vec![PairedHostRecord {
                host_id: "host".into(),
                host_name: "host".into(),
                address: "fixture".into(),
                port: 1,
                cert_fingerprint: "test".into(),
                auth_token: "test".into(),
                clipboard_enabled: !enabled,
                selected_display_id: None,
            }];
            ctrl.set_clipboard_sync("host", enabled);
        });
    }

    fn permitted(&self) -> bool {
        self.ctrl.read_with(self.app, |ctrl, _| ctrl.clipboard_lease.permitted())
    }

    fn sync_is_off(&mut self, index: usize) {
        let ack = ClipboardAck {
            update_id: self.updates[index].0.clone(),
            host_seq: 0,
            applied: false,
            reason: Some("clipboard_sync_disabled".into()),
        };
        self.host_says(HostClientEvent::ClipboardAck(ack));
    }
}

fn display_changed() -> HostClientEvent {
    HostClientEvent::ControlStateChanged(deskpane_protocol::ControlState {
        active: false,
        reason: "display_changed".into(),
    })
}

fn access_ends_with_control(app: &mut TestAppContext) {
    for displays in [false, true] {
        // Nothing copied while the picture is lost or the displays change is
        // sent, neither then nor later.
        let mut session = Session::waiting(app);
        let pause = |session: &mut Session| {
            if displays {
                session.host_says(display_changed());
            } else {
                session.picture(false);
            }
        };
        pause(&mut session);
        assert!(!session.permitted());
        session.clipboard.copy(2, "private");
        session.tick();
        session.confirm(0);
        session.picture(true);
        assert!(session.permitted());
        session.tick();
        assert_eq!(session.pasted(), 0);
        assert_eq!(session.texts(), ["A"]);
        session.over(3);

        // Text that has not left yet is taken back. The first copy fills the
        // pipe, so the second one still waits behind it.
        let long = "x".repeat(8000);
        session.clipboard.copy(4, &long);
        session.tick();
        session.begins_to_send();
        session.clipboard.copy(5, "unsent");
        session.tick();
        pause(&mut session);
        session.picture(true);
        session.tick();
        assert_eq!(session.pasted(), 0);
        assert_eq!(session.texts(), ["A", "B", &long]);
        session.shortcut();
        session.confirm(2);
        assert_eq!(session.pasted(), 0, "the Host never got the newest copy");
        session.over(6);
    }

    // A window that is covered or minimized only lost the user's attention.
    let mut session = Session::waiting(app);
    session.confirm(0);
    assert_eq!(session.pasted(), 1);
    let status = |state: VideoStreamState, reason: &str| {
        let status = serde_json::json!({ "stream_id": 0, "state": state, "reason": reason });
        HostClientEvent::VideoStreamStatus(serde_json::from_value(status).unwrap())
    };
    session.ctrl.update(session.app, |ctrl, _| {
        ctrl.video_router.network_video_active = true;
        ctrl.set_session_window_focused(false);
        ctrl.set_session_visible(false);
        assert!(!ctrl.input_controller.video_signal_active);
    });
    assert!(session.permitted());
    session.clipboard.copy(2, "from the window on top");
    session.tick();
    assert_eq!(session.pasted(), 0);
    assert_eq!(session.texts(), ["A", "from the window on top"]);
    session.clipboard.copy(3, "just before returning");
    session.ctrl.update(session.app, |ctrl, _| {
        ctrl.set_session_visible(true);
        ctrl.set_session_window_focused(true);
    });
    session.host_says(status(VideoStreamState::Stopped, "stopped_by_client"));
    session.picture(true);
    session.shortcut();
    assert_eq!(session.pasted(), 0);
    assert_eq!(session.texts().last(), Some(&"just before returning"));
    session.confirm(2);
    assert_eq!(session.pasted(), 1);

    // But not if the Host ends control meanwhile, or the picture fails.
    for failure in [display_changed(), status(VideoStreamState::Error, "test")] {
        let mut session = Session::waiting(app);
        session.ctrl.update(session.app, |ctrl, _| {
            ctrl.video_router.network_video_active = true;
            ctrl.set_session_visible(false);
            ctrl.set_session_visible(true);
        });
        session.host_says(status(VideoStreamState::Stopped, "stopped_by_client"));
        assert!(session.permitted());
        session.host_says(failure);
        assert!(!session.permitted());
        session.clipboard.copy(2, "private");
        session.tick();
        session.picture(true);
        session.tick();
        assert_eq!(session.pasted(), 0);
        assert_eq!(session.texts(), ["A"]);
    }
}

fn the_host_ends_control_before_the_news_arrives(app: &mut TestAppContext) {
    let mut session = Session::waiting(app);
    let ended = session.network_hears(false, "test");
    session.clipboard.copy(2, "late");
    session.tick();
    assert!(!session.permitted());
    session.shortcut();
    let returned = session.network_hears(true, "test");
    session.clipboard.copy(3, "meanwhile");
    session.tick();
    session.host_says(ended);
    session.clipboard.copy(4, "meanwhile, too");
    session.tick();
    session.host_says(returned);
    session.tick();
    assert!(session.permitted());
    session.confirm(0);
    session.pasted();
    assert_eq!(session.texts(), ["A"]);
    session.over(5);
}

fn a_copy_right_after_access_returned_is_news(app: &mut TestAppContext) {
    for displays in [false, true] {
        let mut session = Session::waiting(app);
        session.confirm(0);
        assert_eq!(session.pasted(), 1);
        if displays {
            session.host_control(false, "display_changed");
        } else {
            session.sync(false);
        }
        assert!(!session.permitted());
        session.clipboard.copy(2, "private");
        session.tick();
        if displays {
            session.picture(true);
        } else {
            session.sync(true);
        }
        assert!(session.permitted());
        // Before the next tick.
        session.clipboard.copy(3, "new");
        session.shortcut();
        session.tick();
        assert_eq!(session.pasted(), 0);
        assert_eq!(session.texts(), ["A", "new"]);
        session.confirm(0);
        assert_eq!(session.pasted(), 0, "not the answer it waits for");
        session.confirm(1);
        assert_eq!(session.pasted(), 1);
        session.confirm(1);
        session.tick();
        assert_eq!(session.pasted(), 0);
    }
}

fn copies_without_text(app: &mut TestAppContext) {
    for busy in [false, true] {
        let mut session = Session::waiting(app);
        if busy {
            session.clipboard.set(None, 2, ClipboardText::Busy);
            session.tick();
        }
        session.clipboard.set(None, 2, ClipboardText::None);
        session.confirm(0);
        session.tick();
        assert_eq!(session.pasted(), 0, "the shortcut was for A");
        // A new one takes what the Host has.
        session.shortcut();
        assert_eq!(session.pasted(), 1);
        session.over(3);
    }

    // The same before A has arrived. The new shortcut waits for it.
    let mut session = Session::waiting(app);
    session.clipboard.set(None, 2, ClipboardText::None);
    session.tick();
    session.shortcut();
    session.tick();
    assert_eq!(session.pasted(), 0);
    session.confirm(0);
    assert_eq!(session.pasted(), 1);
}

fn late_answers_that_sync_is_off(app: &mut TestAppContext) {
    // B is on its way, or was refused here.
    let mut session = Session::waiting(app);
    session.clipboard.copy(2, "B");
    session.tick();
    assert_eq!(session.pasted(), 0);
    session.sync_is_off(0);
    session.shortcut();
    session.tick();
    assert_eq!(session.pasted(), 0);
    session.confirm(1);
    assert_eq!(session.pasted(), 1);

    let mut session = Session::waiting(app);
    session.clipboard.set(None, 2, ClipboardText::TooLarge);
    session.tick();
    session.sync_is_off(0);
    session.shortcut();
    session.tick();
    assert_eq!(session.pasted(), 0);

    // It counts for the copy that it answers.
    let mut session = Session::waiting(app);
    session.sync_is_off(0);
    assert_eq!(session.pasted(), 0);
    session.shortcut();
    assert_eq!(session.pasted(), 1);
}
