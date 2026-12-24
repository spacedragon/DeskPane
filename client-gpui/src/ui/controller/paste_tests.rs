//! Drives the real controller through the entry points for keys and Host
//! messages, and reads what reaches the wire. Runs in a child process with an
//! empty profile. The clipboard is a stand-in.
use super::*;
use crate::transport::client::shutdown::{Pipe, connect};
use core::prelude::v1::test; // not the one of gpui
use deskpane_protocol::{ClipboardAck, InputEvent, KeyCode, read_message};
use gpui_kit::{Entity, TestAppContext};
use std::process::Command;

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
    updates: Vec<(String, String)>,
}

impl<'a> Session<'a> {
    /// A session with control. The user copied "A" and pasted it.
    fn waiting(app: &'a mut TestAppContext) -> Self {
        let (tx, peers) = async_channel::unbounded();
        let (client, _events) = HostSessionClient::new(Arc::new(Pipe(tx)));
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
            updates: Vec::new(),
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
            let message = runtime.block_on(async {
                let read =
                    tokio::time::timeout(Duration::from_secs(5), read_message(&mut self.peer));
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
}
