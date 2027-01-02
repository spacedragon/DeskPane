//! Drives the real controller through the entry points for keys and Host
//! messages, and reads what reaches the wire. Runs in a child process with an
//! empty profile. The clipboard is a stand-in.
use super::*;
use crate::transport::client::shutdown::{
    PIPE_CAPACITY, Pipe, block_write, connect, connect_with_policy, write_progress,
};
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
    fn write_text(&mut self, text: &str) -> Option<i64> {
        let count = self.change_count() + 1;
        self.copy(count, text);
        Some(count)
    }
}

struct Session<'a> {
    app: &'a mut TestAppContext,
    ctrl: Entity<AppController>,
    clipboard: Fake,
    peer: tokio::io::DuplexStream,
    events: Receiver<HostClientEvent>,
    peers: Receiver<tokio::io::DuplexStream>,
    session_id: u64,
    // An answer belongs to the stream that received the update, even on replay.
    updates: Vec<(String, String, u64)>,
    toggles: Vec<bool>,
    /// Bytes already taken from `peer`.
    begun: Vec<u8>,
}

impl<'a> Session<'a> {
    /// A session with control. The user copied "A" and pasted it.
    fn waiting(app: &'a mut TestAppContext) -> Self {
        Self::start(app, false)
    }

    fn start(app: &'a mut TestAppContext, negotiated: bool) -> Self {
        let mut session = Self::open(app, negotiated, false);
        session.clipboard.copy(1, "A");
        session.shortcut();
        assert_eq!(session.pasted(), 0);
        assert_eq!(session.texts(), ["A"]);
        session
    }

    // Leave the controller's DesktopClipboard in place for private display tests.
    fn open(app: &'a mut TestAppContext, negotiated: bool, native: bool) -> Self {
        let (tx, peers) = async_channel::unbounded();
        let (client, events) = HostSessionClient::new(Arc::new(Pipe(tx)));
        let rt = crate::transport::client::shared_runtime();
        let peer = if negotiated {
            rt.block_on(crate::transport::client::shutdown::connect_with_epoch(
                &client, &peers, "host", Some(1), 60000, Some(1),
            ))
        } else {
            rt.block_on(connect(&client, &peers, "host", true))
        };
        let clipboard = Fake(Arc::new(parking_lot::Mutex::new((
            None,
            0,
            ClipboardText::None,
        ))));
        let ctrl = app.new(|cx| AppController::new(None, None, cx));
        ctrl.update(app, |ctrl, _| {
            // Construction and standby preview ran before these replacements.
            assert!(ctrl.video_devices.is_empty() && ctrl.current_frame.is_none());
            assert!(ctrl.audio_snapshot.inputs.is_empty() && ctrl.audio_snapshot.outputs.is_empty());
            assert!(!ctrl.audio_snapshot.is_running);
            ctrl.host_client = Arc::new(client);
            if !native {
                ctrl.local_clipboard = Box::new(clipboard.clone());
            }
            ctrl.input_since = Instant::now();
        });
        let mut session = Self {
            app,
            ctrl,
            clipboard,
            peer,
            events,
            peers,
            session_id: 0,
            updates: Vec::new(),
            toggles: Vec::new(),
            begun: Vec::new(),
        };
        let (_, connected) = session.read_connection();
        session.connect();
        if negotiated {
            let HostClientEvent::Connected { welcome, session_id, .. } = connected else { panic!() };
            let epoch = welcome.capabilities.text_control_epoch.unwrap();
            session.ctrl.update(session.app, |ctrl, _| {
                ctrl.access.observed_control = Some((session_id, epoch));
                let msgs = ctrl.input_controller.set_user_control_enabled(true);
                ctrl.send_control(msgs);
                assert!(ctrl.access.lease.permitted());
            });
        }
        session
    }

    fn read_connection(&mut self) -> (HostClientEvent, HostClientEvent) {
        let connecting = self.next_event();
        assert!(matches!(connecting, HostClientEvent::Connecting { .. }));
        let connected = self.next_event();
        let HostClientEvent::Connected { session_id, .. } = connected else {
            panic!("expected the pipe handshake");
        };
        assert_ne!(self.session_id, session_id);
        self.session_id = session_id;
        (connecting, connected)
    }

    // Redial on the same client so the new stream gets a distinct session ID.
    fn redial(&mut self, policy: u64) -> (HostClientEvent, HostClientEvent) {
        let client = self.ctrl.read_with(self.app, |ctrl, _| ctrl.host_client.clone());
        self.peer = crate::transport::client::shared_runtime()
            .block_on(connect_with_policy(&client, &self.peers, "host", Some(policy)));
        self.read_connection()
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
        self.answer(self.updates[index].2, ClipboardAck {
            update_id: self.updates[index].0.clone(),
            host_seq: index as u64 + 1,
            applied: true,
            reason: None,
        });
    }

    fn answer(&mut self, id: u64, ack: ClipboardAck) {
        self.ctrl.update(self.app, |ctrl, cx| {
            ctrl.handle_host_event(HostClientEvent::ClipboardAck(id, ack), cx);
        });
    }

    fn tick(&mut self) {
        self.ctrl
            .update(self.app, |ctrl, _| ctrl.on_periodic_tick(1));
    }

    /// Reads everything sent so far. Returns how often V was pressed.
    fn pasted(&mut self) -> usize {
        self.observe_input(|_| {})
    }

    fn observe_input(&mut self, mut observe: impl FnMut(&InputEvent)) -> usize {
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
                MessageBody::ClipboardToggle(toggle) => self.toggles.push(toggle.enabled),
                MessageBody::ClipboardAck(ack) if ack.update_id == "marker" => return presses,
                MessageBody::ClipboardUpdate(update) => {
                    self.updates.push((update.update_id, update.text, self.session_id))
                }
                MessageBody::InputEvent(event) => {
                    observe(&event.event);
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
        self.updates.iter().map(|(_, text, _)| text.as_str()).collect()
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
    #[cfg(target_os = "macos")]
    NativeBridge::isolate_test_process();
    #[cfg(not(deskpane_isolated_tests))]
    let temp = tempfile::tempdir().unwrap();
    #[cfg(not(deskpane_isolated_tests))]
    let profile = temp.path();
    #[cfg(deskpane_isolated_tests)]
    let profile = crate::platform::profile_dir();
    let output = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "ui::controller::paste_tests::child",
            "--ignored",
            "--nocapture",
        ])
        .env(CHILD, "1")
        .env(crate::platform::PROFILE_VAR, &profile)
        .env("DESKPANE_LOOPBACK_ONLY", "1")
        .env_remove("DESKPANE_PASTEBOARD")
        .env(crate::platform::local_host::MOCK_VAR, "1")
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
    #[cfg(target_os = "macos")]
    NativeBridge::isolate_test_process();
    if std::env::var_os(CHILD).is_none() {
        return;
    }
    assert_eq!(std::env::var_os(CHILD).as_deref(), Some(std::ffi::OsStr::new("1")));
    assert!(deskpane_iroh::loopback_only());
    assert!(crate::platform::local_host::mock());
    let profile = std::env::var_os(crate::platform::PROFILE_VAR).expect("no profile");
    assert!(!profile.is_empty());
    assert_eq!(crate::platform::profile_dir(), std::path::PathBuf::from(&profile));
    #[cfg(target_os = "macos")]
    assert!(!NativeBridge::clipboard_supported());
    #[cfg(windows)]
    {
        assert_eq!(NativeBridge::key_capture_counts(), (0, 0));
        assert_eq!(NativeBridge::device_counts(), (0, 0, 0));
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
    let mut session = Session::start(&mut app, true);
    for active in [false, true] {
        session.host_control(active, "test");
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
    session.redial(1);
    session.connect();
    session.confirm(0);
    assert_eq!(session.ctrl.read_with(session.app, |ctrl, _| ctrl.clipboard_controller.last_confirmed_host_seq), 0);
    session.over(2);

    access_ends_with_control(&mut app);
    the_host_ends_control_before_the_news_arrives(&mut app);
    a_copy_right_after_access_returned_is_news(&mut app);
    a_host_policy_change_retires_the_baseline(&mut app);
    old_host_text_cannot_use_a_new_grant(&mut app);
    old_host_text_does_not_cross_a_handover(&mut app);
    copies_without_text(&mut app);
    late_answers_that_sync_is_off(&mut app);
    #[cfg(all(target_os = "macos", deskpane_isolated_tests))]
    negative_answers_with_live_access(&mut app);
    #[cfg(deskpane_isolated_tests)]
    {
        busy_at_pop(&mut app);
        busy_during_paste(&mut app);
        busy_before_dequeue(&mut app);
        busy_after_submission(&mut app);
        released_between_holds(&mut app);
    }

    // The controller did ask to capture keys, and only the stand-in heard.
    #[cfg(windows)]
    {
        let (began, ended) = NativeBridge::key_capture_counts();
        assert!(began > 0 && ended > 0, "{began} {ended}");
    }

    #[cfg(windows)]
    {
        // This branch already suppresses device access before the backend.
        let (lists, renders, probes) = NativeBridge::device_counts();
        assert_eq!((lists, renders), (0, 0));
        assert!(probes > 0);
        NativeBridge::exercise_fake_device_list();
        let until = Instant::now() + Duration::from_secs(5);
        while NativeBridge::device_counts().0 == 0 && Instant::now() < until {
            std::thread::yield_now();
        }
        let (lists, renders, probes) = NativeBridge::device_counts();
        assert!(lists > 0 && probes > 0 && renders == 0, "{lists} {renders} {probes}");
    }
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
        let state = deskpane_protocol::ControlState {
            text_control_epoch: (reason != "display_changed").then_some(if active { 2 } else { 0 }),
            active, reason: reason.into(),
        };
        let message = WireMessage::v1(MessageBody::ControlState(state.clone()));
        crate::transport::client::shared_runtime().block_on(async {
            tokio::time::timeout(Duration::from_secs(5), async {
                deskpane_protocol::write_message(&mut self.peer, &message).await.unwrap();
                loop {
                    if let HostClientEvent::ControlStateChanged(id, generation, news) = self.events.recv().await.unwrap() {
                        assert_eq!(news, state);
                        return HostClientEvent::ControlStateChanged(id, generation, news);
                    }
                }
            }).await.expect("the reader did not report the control change")
        })
    }

    fn host_control(&mut self, active: bool, reason: &str) {
        let news = self.network_hears(active, reason);
        self.host_says(news);
    }

    fn record(enabled: bool) -> PairedHostRecord {
        PairedHostRecord {
            host_id: "host".into(),
            host_name: "host".into(),
            address: "fixture".into(),
            port: 1,
            cert_fingerprint: "test".into(),
            auth_token: "test".into(),
            clipboard_enabled: enabled,
            selected_display_id: None,
            client_id: None,
            wake_interfaces: Vec::new(),
            power_capable: None,
        }
    }

    /// The user turns clipboard sync on or off.
    fn sync(&mut self, enabled: bool) {
        self.ctrl.update(self.app, |ctrl, _| {
            ctrl.desktop_access.clipboard = true;
            ctrl.lifecycle.active_host_id = Some("host".into());
            ctrl.store_data.hosts = vec![Self::record(!enabled)];
            ctrl.set_clipboard_sync("host", enabled);
        });
    }

    fn next_event(&self) -> HostClientEvent {
        crate::transport::client::shared_runtime().block_on(async {
            tokio::time::timeout(Duration::from_secs(5), self.events.recv()).await.unwrap().unwrap()
        })
    }

    fn policy(&mut self, generation: u64) -> HostClientEvent {
        let msg = WireMessage::v1(MessageBody::ClipboardPolicy { generation });
        crate::transport::client::shared_runtime().block_on(async {
            deskpane_protocol::write_message(&mut self.peer, &msg).await.unwrap();
        });
        loop {
            let event = self.next_event();
            if matches!(event, HostClientEvent::ClipboardPolicyChanged(_)) {
                return event;
            }
        }
    }

    /// The network has read it. The user interface has yet to handle it.
    fn host_text(&mut self, text: &str, host_seq: u64) -> HostClientEvent {
        let msg = WireMessage::v1(MessageBody::ClipboardUpdate(deskpane_protocol::ClipboardUpdate {
            update_id: text.into(),
            source_device_id: "host".into(),
            host_seq: Some(host_seq),
            text: text.into(),
        }));
        crate::transport::client::shared_runtime().block_on(async {
            deskpane_protocol::write_message(&mut self.peer, &msg).await.unwrap();
        });
        loop {
            let event = self.next_event();
            if matches!(event, HostClientEvent::ClipboardUpdate(..)) {
                return event;
            }
        }
    }

    fn permitted(&self) -> bool {
        self.ctrl.read_with(self.app, |ctrl, _| ctrl.access.lease.permitted())
    }

    fn sync_is_off(&mut self, index: usize) {
        let ack = ClipboardAck {
            update_id: self.updates[index].0.clone(),
            host_seq: 0,
            applied: false,
            reason: Some("clipboard_sync_disabled".into()),
        };
        self.answer(self.updates[index].2, ack);
    }
}

fn a_host_policy_change_retires_the_baseline(app: &mut TestAppContext) {
    for (coalesced, reconnect) in [(false, None), (true, None), (false, Some(true)), (false, Some(false))] {
        let mut session = Session::waiting(app);
        if let Some(saved) = reconnect {
            session.ctrl.update(session.app, |ctrl, _| {
                ctrl.clear_desktop_access();
                ctrl.media_host_id = Some("host".into());
                ctrl.lifecycle.session_open = true;
                ctrl.lifecycle.desired_control_state = ControlState::Controlling;
                ctrl.store_data.hosts = vec![Session::record(saved)];
            });
            let (connecting, connected) = session.redial(0);
            session.host_says(connecting);
            session.host_says(connected);
            assert_eq!(session.pasted(), 0);
            assert_eq!(session.toggles, [saved]);
            assert_eq!(session.ctrl.read_with(session.app, |ctrl, _| ctrl.clipboard_controller.enabled), saved);
        } else if !coalesced {
            let off = session.policy(0);
            session.host_says(off);
            session.sync(false);
            session.sync(true);
        }
        if !coalesced {
            assert!(!session.permitted());
            for count in [2, 3] {
                session.clipboard.copy(count, "blocked");
                session.tick();
            }
            assert_eq!(session.pasted(), 0);
            assert_eq!(session.texts(), ["A"]);
        }
        // No poll between the private copy and the return of permission.
        session.clipboard.copy(4, "private");
        let on = session.policy(3);
        session.tick(); // Network has heard, UI event still pending.
        session.host_says(on);
        session.tick();
        session.confirm(0);
        if reconnect == Some(false) {
            assert!(!session.permitted());
            session.sync(true);
        }
        assert!(session.permitted());
        assert_eq!(session.pasted(), 0);
        assert_eq!(session.texts(), ["A"]);
        session.over(5);
    }
}

fn old_host_text_cannot_use_a_new_grant(app: &mut TestAppContext) {
    let mut session = Session::waiting(app);
    let msg = WireMessage::v1(MessageBody::ClipboardUpdate(deskpane_protocol::ClipboardUpdate {
        update_id: "old".into(),
        source_device_id: "host".into(),
        host_seq: Some(42),
        text: "old grant".into(),
    }));
    crate::transport::client::shared_runtime().block_on(async {
        deskpane_protocol::write_message(&mut session.peer, &msg).await.unwrap();
    });
    let (id, arrived, update) = loop {
        if let HostClientEvent::ClipboardUpdate(id, arrived, update) = session.next_event() {
            break (id, arrived, update);
        }
    };
    // Stop between the UI's initial validation and its access refresh.
    assert!(session.ctrl.read_with(session.app, |ctrl, _| ctrl.host_client.clipboard_still_holds(id, arrived)));
    let changed = session.policy(2);
    session.ctrl.update(session.app, |ctrl, _| {
        ctrl.apply_host_text(id, arrived, &update, |_, _| panic!("old text used the new grant"));
        assert_ne!(ctrl.clipboard_controller.last_confirmed_host_seq, 42);
    });
    session.host_says(changed);
    assert!(session.permitted());
    let HostClientEvent::ClipboardUpdate(id, arrived, fresh) = session.host_text("fresh", 43)
        else { panic!() };
    session.ctrl.update(session.app, |ctrl, _| {
        ctrl.apply_host_text(id, arrived, &fresh, |_, text| {
            assert_eq!(text, "fresh");
            Some(2)
        });
        assert_eq!(ctrl.clipboard_controller.last_confirmed_host_seq, 43);
    });
}

/// The user interface handles text of the Host late, when another process had
/// the clipboard meanwhile and the user copied something there.
fn old_host_text_does_not_cross_a_handover(app: &mut TestAppContext) {
    use crate::model::clipboard_owner::Turn;
    let mut wrong = Vec::new();
    for arrives in ["without a handover", "before the handover", "during the other turn", "unnoticed during it"] {
        let mut session = Session::waiting(app);
        session.confirm(0);
        assert_eq!(session.pasted(), 1);
        let mut other = ClipboardOwner::open_default();
        let mut take = || {
            other.check(|| true, Some("other"), false);
            assert!(matches!(other.check(|| true, Some("other"), true), Turn::Taken { .. }));
        };
        let focus = |session: &mut Session, focused| {
            session.ctrl.update(session.app, |ctrl, _| ctrl.set_session_window_focused(focused));
        };
        let late = match arrives {
            "without a handover" => session.host_text("old", 10),
            "before the handover" => {
                let late = session.host_text("old", 10);
                focus(&mut session, false);
                take();
                late
            }
            when => {
                focus(&mut session, false);
                take();
                if when == "during the other turn" {
                    std::thread::sleep(Duration::from_millis(110));
                    session.tick();
                    assert!(!session.permitted());
                }
                session.host_text("old", 10)
            }
        };
        let handover = arrives != "without a handover";
        if handover {
            session.clipboard.copy(5, "copied elsewhere");
            focus(&mut session, true);
            assert!(session.permitted());
        }
        session.host_says(late);
        session.shortcut();
        let pasted = session.pasted();
        let ClipboardText::Text(local) = session.clipboard.read_text() else { panic!() };
        let expected = if handover { ("copied elsewhere", 0) } else { ("old", 1) };
        if (local.as_str(), pasted) != expected {
            wrong.push(format!("{arrives}: local text {local:?}, pasted {pasted}"));
        }
        // What the Host copies from now on arrives.
        let fresh = session.host_text("fresh", 11);
        session.host_says(fresh);
        assert_eq!(session.clipboard.read_text(), ClipboardText::Text("fresh".into()));
        session.shortcut();
        assert_eq!(session.pasted(), 1);
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

fn display_changed(id: u64) -> HostClientEvent {
    HostClientEvent::ControlStateChanged(id, 0, deskpane_protocol::ControlState {
        text_control_epoch: None,
        active: false,
        reason: "display_changed".into(),
    })
}

/// Once a prefix has left, neither a suffix nor any later frame is legal.
fn partial_copy_ends_the_stream(app: &mut TestAppContext, pause: impl FnOnce(&mut Session)) {
    let mut session = Session::waiting(app);
    session.confirm(0);
    assert_eq!(session.pasted(), 1);
    let long = "x".repeat(8000);
    session.clipboard.copy(4, &long);
    session.tick();
    let (client, grant, frame) = session.ctrl.read_with(session.app, |ctrl, _| {
        let clip = &ctrl.clipboard_controller;
        let update = deskpane_protocol::ClipboardUpdate {
            update_id: clip.pending_text_id().into(),
            source_device_id: clip.local_device_id.clone(),
            host_seq: None,
            text: long,
        };
        let frame = deskpane_protocol::framing::encode_frame(
            &WireMessage::v1(MessageBody::ClipboardUpdate(update)),
        ).unwrap();
        (ctrl.host_client.clone(), ctrl.access.grant.clone().unwrap(), frame)
    });
    session.begins_to_send();
    assert_eq!(write_progress(&client), (0, true));
    session.clipboard.copy(5, "unsent");
    session.tick();
    assert_eq!(write_progress(&client), (1, true));
    assert!(grant.is_live());
    pause(&mut session);
    assert!(!grant.is_live() && !session.permitted());
    let mut received = session.begun;
    crate::transport::client::shared_runtime().block_on(async {
        tokio::time::timeout(Duration::from_secs(5), async {
            // Do not free more room until the writer has retired the stream.
            loop {
                if let HostClientEvent::Disconnected { reason, .. } = session.events.recv().await.unwrap() {
                    let error = deskpane_protocol::FrameError::Io(std::io::ErrorKind::PermissionDenied.into());
                    assert_eq!(reason, tr::send_failed(&error));
                    break;
                }
            }
            session.peer.read_to_end(&mut received).await.unwrap();
            // The first read freed one byte. The writer may have refilled it.
            assert!((PIPE_CAPACITY..=PIPE_CAPACITY + 1).contains(&received.len()));
            assert!(received.len() < frame.len() && frame.starts_with(&received));
        }).await.expect("missing EOF or disconnect after a partial copy");
    });
}

fn access_ends_with_control(app: &mut TestAppContext) {
    for displays in [false, true] {
        // Nothing copied while the picture is lost or the displays change is
        // sent, neither then nor later.
        let mut session = Session::waiting(app);
        let pause = |session: &mut Session| {
            if displays {
                session.host_says(display_changed(session.session_id));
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

        // Deliver all of copy 4, but leave it unconfirmed. Only a non-copy
        // frame may finish on this stream after control is withdrawn.
        let long = "x".repeat(8000);
        session.clipboard.copy(4, &long);
        session.tick();
        assert_eq!(session.pasted(), 0);
        assert_eq!(session.texts(), ["A", "B", &long]);
        let client = session.ctrl.read_with(session.app, |ctrl, _| {
            assert_eq!(ctrl.clipboard_controller.pending_text_id(), session.updates[2].0);
            ctrl.host_client.clone()
        });
        let runtime = crate::transport::client::shared_runtime();
        let frame = runtime.block_on(async {
            tokio::time::timeout(Duration::from_secs(5), block_write(&client, &mut session.peer))
                .await.unwrap()
        });
        assert!(frame.len() > PIPE_CAPACITY + 4);
        assert_eq!(write_progress(&client), (0, false));
        session.clipboard.copy(5, "unsent");
        session.tick();
        session.ctrl.read_with(session.app, |ctrl, _| {
            assert_ne!(ctrl.clipboard_controller.pending_text_id(), session.updates[2].0);
        });
        assert_eq!(write_progress(&client), (1, false));
        pause(&mut session);
        assert!(!session.permitted());
        runtime.block_on(async {
            let mut tail = vec![0; frame.len() - 4];
            tokio::time::timeout(Duration::from_secs(5), session.peer.read_exact(&mut tail))
                .await.unwrap().unwrap();
            assert_eq!(tail, frame[4..]);
        });
        session.picture(true);
        session.tick();
        assert_eq!(session.pasted(), 0);
        assert_eq!(session.texts(), ["A", "B", &long]);
        session.shortcut();
        session.confirm(2);
        assert_eq!(session.pasted(), 0, "the Host never got the newest copy");
        session.over(6);
        assert_eq!(session.texts(), ["A", "B", &long, "B"]);

        partial_copy_ends_the_stream(app, pause);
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
    for displays in [true, false] {
        let mut session = Session::waiting(app);
        session.ctrl.update(session.app, |ctrl, _| {
            ctrl.video_router.network_video_active = true;
            ctrl.set_session_visible(false);
            ctrl.set_session_visible(true);
        });
        session.host_says(status(VideoStreamState::Stopped, "stopped_by_client"));
        assert!(session.permitted());
        session.host_says(if displays { display_changed(session.session_id) } else { status(VideoStreamState::Error, "test") });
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
    let mut session = Session::start(app, true);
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

// Keep the same grant throughout, including after a negative ACK.
#[cfg(all(target_os = "macos", deskpane_isolated_tests))]
fn negative_answers_with_live_access(app: &mut TestAppContext) {
    // Let the real reader attach the session ID, then dispatch that very event.
    fn deliver(s: &mut Session<'_>, ack: &ClipboardAck) {
        let message = WireMessage::v1(MessageBody::ClipboardAck(ack.clone()));
        crate::transport::client::shared_runtime().block_on(async {
            deskpane_protocol::write_message(&mut s.peer, &message).await.unwrap();
        });
        loop {
            let event = s.next_event();
            match &event {
                HostClientEvent::RttUpdated { .. } => continue,
                HostClientEvent::ClipboardAck(id, received) => {
                    assert_eq!(*id, s.session_id);
                    assert_eq!(received, ack);
                }
                _ => panic!("unexpected event while waiting for the clipboard answer"),
            }
            s.host_says(event);
            break;
        }
    }

    let refused = Some(Paste::Refuse(Undelivered::Failed));
    for (reason, seq, outcome) in [
        ("OpenClipboard failed", 1, refused),
        ("write_failed", 0, refused),
        ("clipboard_sync_disabled", 0, None),
    ] {
        let mut s = Session::waiting(app);
        let session = s.session_id;
        let (epoch, grant) = s.ctrl.read_with(s.app, |c, _| {
            (c.access.lease.generation(), c.access.grant.clone().unwrap())
        });
        let check = |s: &Session<'_>, waiting: Option<&str>, decision: Option<Paste>| {
            s.ctrl.read_with(s.app, |c, _| {
                assert!(c.host_client.is_current_session(session));
                assert!(c.access.lease.holds(epoch) && grant.is_live());
                assert!(c.access.grant.as_ref().is_some_and(|g| g.is_live()));
                let clip = &c.clipboard_controller;
                assert!(clip.connected && clip.enabled);
                assert_eq!(clip.pending_update_id(), waiting);
                assert_eq!(clip.paste.waiting_update(epoch), waiting);
                assert_eq!(clip.paste.outcome(), decision);
                let since = c.input_controller.paste_waiting_since();
                assert_eq!(since.is_some(), waiting.is_some());
                since
            })
        };

        let (a, _, source) = s.updates[0].clone();
        assert_eq!(source, session);
        check(&s, Some(&a), Some(Paste::Wait)).unwrap();
        let failed = ClipboardAck {
            update_id: a.clone(),
            host_seq: seq,
            applied: false,
            reason: Some(reason.into()),
        };
        let late = ClipboardAck { update_id: a, host_seq: 1, applied: true, reason: None };
        for reply in [&failed, &failed, &late] {
            deliver(&mut s, reply);
            assert_eq!(check(&s, None, outcome), None);
            assert_eq!(s.pasted(), 0, "{reason} released the original shortcut");
        }
        s.ctrl.read_with(s.app, |c, _| {
            assert_eq!(c.clipboard_controller.last_confirmed_host_seq, seq);
            assert!(c.clipboard_controller.last_synced_at.is_none());
        });
        s.tick();
        assert_eq!(s.pasted(), 0);
        assert_eq!(s.texts(), ["A"]);

        if outcome == refused {
            // Even a new shortcut cannot paste an older value after a write failure.
            s.shortcut();
            assert_eq!(check(&s, None, refused), None);
            assert_eq!(s.pasted(), 0);
            assert_eq!(s.texts(), ["A"]);
            continue;
        }

        // The standalone shortcut after a disabled answer is covered above.
        // Here the user has copied B and already pressed paste for B.
        s.clipboard.copy(2, "B");
        s.shortcut();
        assert_eq!(s.pasted(), 0);
        assert_eq!(s.texts(), ["A", "B"]);
        let (b, _, source) = s.updates[1].clone();
        assert_eq!(source, session);
        assert_ne!(failed.update_id, b);
        let since = check(&s, Some(&b), Some(Paste::Wait)).unwrap();
        deliver(&mut s, &failed);
        assert_eq!(check(&s, Some(&b), Some(Paste::Wait)), Some(since));
        assert_eq!(s.pasted(), 0, "old disabled answer released B");

        let success = ClipboardAck { update_id: b, host_seq: 1, applied: true, reason: None };
        deliver(&mut s, &success);
        assert_eq!(check(&s, None, Some(Paste::Now)), None);
        assert_eq!(s.pasted(), 1);
        deliver(&mut s, &success);
        s.tick();
        assert_eq!(check(&s, None, Some(Paste::Now)), None);
        assert_eq!(s.pasted(), 0, "duplicate success pasted B twice");
        assert_eq!(s.texts(), ["A", "B"]);
    }
}

#[cfg(target_os = "linux")]
mod linux_device;

// Keep the UI idle until the transport has taken the queued text. Each case
// starts with a pending paste for that exact update, on the same connection.
#[cfg(deskpane_isolated_tests)]
fn busy_during_paste(app: &mut TestAppContext) {
    use tokio::time::{sleep, timeout};
    let runtime = crate::transport::client::shared_runtime();
    let bound = Duration::from_secs(5);
    for mode in ["release", "timeout", "host withdrawal", "ui poll"] {
        let mut s = Session::start(app, mode == "host withdrawal");
        s.confirm(0);
        assert_eq!(s.pasted(), 1);
        let (client, claim, grant, epoch) = s.ctrl.read_with(s.app, |c, _| {
            (c.host_client.clone(), c.clipboard_owner.claim().unwrap().clone(),
                c.access.grant.clone().unwrap(), c.access.lease.generation())
        });
        let frame = runtime.block_on(async {
            timeout(bound, block_write(&client, &mut s.peer)).await.unwrap()
        });
        s.clipboard.copy(2, "waiting");
        s.shortcut();
        let source = s.session_id;
        let id = s.ctrl.read_with(s.app, |c, _| {
            assert!(c.input_controller.paste_waiting_since().is_some());
            assert_eq!(c.clipboard_controller.paste.outcome(), Some(Paste::Wait));
            assert!(c.session_toast.is_none());
            c.clipboard_controller.pending_text_id().to_owned()
        });
        let focus = std::fs::File::options().read(true).write(true)
            .open(crate::platform::profile_dir().join("clipboard-owner.focus")).unwrap();
        let focus = crate::model::clipboard_owner::hold_record(focus);
        assert!(matches!(claim.try_hold(), crate::model::clipboard_owner::Attempt::Busy));
        let mut expired = crate::transport::client::shutdown::observe_timeout(&client);
        let start = Instant::now();
        runtime.block_on(async {
            timeout(bound, async {
                let mut tail = vec![0; frame.len() - 4];
                s.peer.read_exact(&mut tail).await.unwrap();
                assert_eq!(tail, frame[4..]);
                while !write_progress(&client).1 {
                    sleep(Duration::from_millis(1)).await;
                }
            }).await.expect("copy never reached the writer");
        });
        assert!(grant.is_live());
        let mut focus = Some(focus);
        match mode {
            "release" => {
                drop(focus);
                assert_eq!(s.pasted(), 0);
                assert!(grant.is_live());
                assert!(matches!(expired.try_recv(), Err(tokio::sync::oneshot::error::TryRecvError::Closed)));
                assert!(s.texts() == ["A", "waiting"]);
                assert_eq!(s.updates[1].0, id);
                s.ctrl.read_with(s.app, |c, _| {
                    assert!(c.access.lease.holds(epoch));
                    assert!(c.input_controller.paste_waiting_since().is_some());
                    assert!(c.session_toast.is_none());
                });
                s.confirm(0);
                assert_eq!(s.pasted(), 0);
                s.confirm(1);
                assert_eq!(s.pasted(), 1);
                s.confirm(1);
                assert_eq!(s.pasted(), 0);
                eprintln!("release: grant live, no timeout, matching ACK released one paste");
                continue;
            }
            "timeout" => {
                assert_eq!(s.pasted(), 0);
                assert!(start.elapsed() >= Duration::from_millis(500));
                expired.try_recv().expect("expected actual permit timeout");
            }
            "ui poll" => {
                s.tick();
                assert_no_copy_bytes(&mut s);
                if grant.is_live() {
                    // Preserve the original cancellation assertion below, but
                    // first record whether the queued copy and shortcut leave.
                    let (waiting, refused) = s.ctrl.read_with(s.app, |c, _| (
                        c.input_controller.paste_waiting_since().is_some(),
                        c.session_toast.as_ref().is_some_and(|t| t.message == tr::paste_not_delivered()),
                    ));
                    let disabled = !s.permitted();
                    drop(focus.take());
                    let presses = s.pasted();
                    let delivered = s.updates.get(1).is_some_and(|update| update.0 == id);
                    let no_timeout = matches!(expired.try_recv(), Err(tokio::sync::oneshot::error::TryRecvError::Closed));
                    if delivered {
                        s.confirm(1);
                    }
                    let after_ack = s.pasted();
                    eprintln!("ui poll: disabled={disabled} waiting={waiting} refused={refused} delivered={delivered} presses={presses} after_ack={after_ack} no_timeout={no_timeout}");
                }
            }
            "host withdrawal" => {
                let off = s.network_hears(false, "test");
                assert!(!grant.is_live());
                assert!(start.elapsed() < Duration::from_millis(500), "withdrawal did not precede the timeout limit");
                s.host_says(off);
            }
            _ => unreachable!(),
        }
        eprintln!("{mode}: live={} elapsed={:?}", grant.is_live(), start.elapsed());
        assert!(!grant.is_live(), "{mode}");
        if mode == "ui poll" {
            assert!(!s.permitted());
            assert_eq!(write_progress(&client), (0, false));
            s.ctrl.read_with(s.app, |c, _| {
                assert!(!c.clipboard_controller.unconfirmed());
                assert!(c.input_controller.paste_waiting_since().is_none());
            });
        }
        drop(focus);
        if mode == "host withdrawal" {
            assert!(!s.permitted());
            s.host_control(true, "test");
        }
        s.tick();
        assert_eq!(s.pasted(), 0);
        assert!(s.texts() == ["A"]);
        if mode != "timeout" {
            assert!(matches!(expired.try_recv(), Err(tokio::sync::oneshot::error::TryRecvError::Closed)));
        }
        s.ctrl.read_with(s.app, |c, _| {
            assert!(Arc::ptr_eq(&claim, c.clipboard_owner.claim().unwrap()));
            assert!(c.access.lease.permitted() && c.access.lease.generation() != epoch);
            assert!(c.access.grant.as_ref().unwrap().is_live());
            assert!(c.input_controller.paste_waiting_since().is_none());
            let toast = &c.session_toast.as_ref().unwrap().message;
            if mode == "host withdrawal" {
                assert_eq!(toast, &tr::remote_paused_input(tr::peer_message("test")));
            } else {
                assert_eq!(toast, tr::paste_not_delivered());
            }
        });
        let late = || HostClientEvent::ClipboardAck(source, ClipboardAck {
            update_id: id.clone(), host_seq: 2, applied: true, reason: None,
        });
        s.host_says(late());
        assert_eq!(s.pasted(), 0);
        s.clipboard.copy(3, "fresh");
        s.shortcut();
        assert_eq!(s.pasted(), 0);
        assert!(s.texts() == ["A", "fresh"]);
        s.host_says(late());
        assert_eq!(s.pasted(), 0);
        s.confirm(1);
        assert_eq!(s.pasted(), 1);
        s.confirm(1);
        assert_eq!(s.pasted(), 0);
        eprintln!("{mode}: no replay, old ACK blocked, fresh paste once");
    }
}

// Drain the current bytes without freeing space before cancellation. Only
// complete non-copy frames may precede the marker that pasted() reads next.
#[cfg(deskpane_isolated_tests)]
fn assert_no_copy_bytes(s: &mut Session) {
    use std::{pin::Pin, task::{Context, Poll, Waker}};
    use tokio::io::{AsyncRead, ReadBuf};
    let mut storage = [0; PIPE_CAPACITY];
    let mut cx = Context::from_waker(Waker::noop());
    let mut received = Vec::new();
    loop {
        let mut buf = ReadBuf::new(&mut storage);
        match Pin::new(&mut s.peer).poll_read(&mut cx, &mut buf) {
            Poll::Pending => break,
            Poll::Ready(Ok(())) if !buf.filled().is_empty() => received.extend_from_slice(buf.filled()),
            _ => panic!("unexpected end before unlock"),
        }
    }
    let mut bytes = received.as_slice();
    while !bytes.is_empty() {
        let msg = deskpane_protocol::decode_frame(bytes).expect("partial frame before unlock");
        let MessageBody::InputEvent(event) = msg.body else { panic!("expected only modifier keys") };
        assert!(matches!(event.event, InputEvent::Key { key: KeyCode::ControlLeft, .. }));
        bytes = &bytes[4 + u32::from_be_bytes(bytes[..4].try_into().unwrap()) as usize..];
    }
}

#[cfg(deskpane_isolated_tests)]
fn busy_focus() -> crate::model::clipboard_owner::Locked {
    let file = std::fs::File::options().read(true).write(true)
        .open(crate::platform::profile_dir().join("clipboard-owner.focus")).unwrap();
    crate::model::clipboard_owner::hold_record(file)
}

// The first poll fails verification. Release exactly when hold returns,
// before the second check in settle_paste on the same controller tick.
#[cfg(deskpane_isolated_tests)]
thread_local! {
    static BETWEEN_HOLDS: std::cell::RefCell<Option<(Option<crate::model::clipboard_owner::Locked>, Vec<(bool, bool)>)>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(deskpane_isolated_tests)]
pub(super) fn after_hold(held: bool, permitted: bool) {
    BETWEEN_HOLDS.with_borrow_mut(|probe| {
        if let Some((lock, calls)) = probe {
            calls.push((held, permitted));
            drop(lock.take());
        }
    });
}

#[cfg(deskpane_isolated_tests)]
fn released_between_holds(app: &mut TestAppContext) {
    for later in [false, true] {
        queued_between_holds(app, later, false);
        queued_between_holds(app, later, true);
    }
    delayed_read_controls(app);
    // Already received, but no answer yet. The shortcut is canceled and
    // the controller cannot claim that the complete frame was recalled.
    let mut s = Session::waiting(app);
    tick_between_holds(&mut s);
    s.ctrl.read_with(s.app, |c, _| {
        assert!(!c.clipboard_controller.unconfirmed());
        assert_eq!(c.session_toast.as_ref().unwrap().message, tr::paste_delivery_unconfirmed());
    });
    s.confirm(0);
    assert_eq!(s.pasted(), 0);
}

#[cfg(deskpane_isolated_tests)]
fn tick_between_holds(s: &mut Session) {
    BETWEEN_HOLDS.set(Some((Some(busy_focus()), Vec::new())));
    s.tick();
    let (lock, calls) = BETWEEN_HOLDS.take().unwrap();
    assert!(lock.is_none());
    assert_eq!(calls, [(false, false), (true, true)]);
}

#[cfg(deskpane_isolated_tests)]
fn blocked_copy(app: &mut TestAppContext) -> Session<'_> {
    let mut s = Session::start(app, true);
    s.confirm(0);
    assert_eq!(s.pasted(), 1);
    let client = s.ctrl.read_with(s.app, |c, _| c.host_client.clone());
    let frame = crate::transport::client::shared_runtime().block_on(async {
        tokio::time::timeout(Duration::from_secs(5), block_write(&client, &mut s.peer)).await.unwrap()
    });
    s.begun.extend_from_slice(&frame[..4]);
    assert!(frame.len() > PIPE_CAPACITY + 4);
    s
}

#[cfg(deskpane_isolated_tests)]
fn queued_between_holds(app: &mut TestAppContext, later: bool, unread: bool) {
    let mut s = blocked_copy(app);
    let client = s.ctrl.read_with(s.app, |c, _| c.host_client.clone());
    if unread {
        s.clipboard.set(None, 2, ClipboardText::Busy);
        s.shortcut();
        let waiting = s.ctrl.read_with(s.app, |c, _| {
            assert!(c.clipboard_controller.paste.is_unread());
            assert!(!c.clipboard_controller.unconfirmed());
            c.input_controller.paste_waiting_since().unwrap()
        });
        s.clipboard.copy(2, "X");
        s.tick();
        s.ctrl.read_with(s.app, |c, _| {
            assert!(!c.clipboard_controller.paste.is_unread());
            assert_eq!(c.input_controller.paste_waiting_since(), Some(waiting));
        });
    } else {
        s.clipboard.copy(2, "X");
        s.shortcut();
    }
    let source = s.session_id;
    let (id, epoch) = s.ctrl.read_with(s.app, |c, _| {
        assert!(c.input_controller.paste_waiting_since().is_some());
        assert_eq!(c.clipboard_controller.paste.outcome(), Some(Paste::Wait));
        assert!(c.session_toast.is_none());
        (c.clipboard_controller.pending_text_id().to_owned(), c.access.lease.generation())
    });
    if later {
        // Both updates are queued on the same grant. Only X was pasted.
        s.clipboard.copy(3, "Y");
        s.ctrl.update(s.app, |c, _| {
            let held = c.hold_clipboard().unwrap();
            assert!(c.send_local_copy(&held));
            assert_ne!(c.clipboard_controller.pending_text_id(), id);
        });
    }
    assert!(!write_progress(&client).1);
    tick_between_holds(&mut s);
    let pending = s.ctrl.read_with(s.app, |c, _| {
        assert!(!c.access.lease.holds(epoch));
        assert!(c.input_controller.paste_waiting_since().is_none());
        assert_eq!(c.session_toast.as_ref().unwrap().message, tr::paste_not_delivered());
        c.clipboard_controller.unconfirmed()
    });
    // Only now let the peer drain the frame ahead of X.
    let progress = write_progress(&client);
    assert!(!progress.1);
    let presses = s.pasted();
    let same_id = s.updates.iter().any(|(update, _, _)| update == &id);
    let late = || HostClientEvent::ClipboardAck(source, ClipboardAck {
        update_id: id.clone(), host_seq: 2, applied: true, reason: None,
    });
    s.host_says(late());
    let after_ack = s.pasted();
    assert_eq!((same_id, pending, presses, after_ack), (false, later, 0, 0));
    if !later {
        s.clipboard.copy(3, "fresh");
    }
    s.shortcut();
    assert_eq!(s.pasted(), 0);
    assert_eq!(s.texts(), ["A", if later { "Y" } else { "fresh" }]);
    s.host_says(late());
    assert_eq!(s.pasted(), 0);
    s.confirm(1);
    assert_eq!(s.pasted(), 1);
    s.confirm(1);
    assert_eq!(s.pasted(), 0);
}

#[cfg(deskpane_isolated_tests)]
fn delayed_read_controls(app: &mut TestAppContext) {
    for mode in ["normal", "new count", "withdraw"] {
        let mut s = blocked_copy(app);
        s.clipboard.set(None, 2, ClipboardText::Busy);
        s.shortcut();
        let grant = s.ctrl.read_with(s.app, |c, _| {
            assert!(c.clipboard_controller.paste.is_unread());
            assert!(c.input_controller.paste_waiting_since().is_some());
            c.access.grant.clone().unwrap()
        });
        if mode == "new count" {
            // Y was never the target of the unread shortcut. Enqueue it
            // before settlement so an incorrect binding would discard it.
            s.clipboard.copy(3, "Y");
            s.ctrl.update(s.app, |c, _| {
                let held = c.hold_clipboard().unwrap();
                assert!(c.send_local_copy(&held));
                assert_eq!(c.clipboard_controller.paste.outcome(), None);
            });
            tick_between_holds(&mut s);
            assert!(grant.is_live());
        } else {
            s.clipboard.copy(2, "X");
            s.tick();
            if mode == "withdraw" {
                let source = s.session_id;
                let id = s.ctrl.read_with(s.app, |c, _| c.clipboard_controller.pending_text_id().to_owned());
                // A real control frame overtakes the blocked writer. A new
                // grant must never resurrect X or accept its confirmation.
                s.host_control(false, "test");
                assert!(!grant.is_live());
                s.host_control(true, "test");
                s.tick();
                s.clipboard.copy(3, "Y");
                s.tick();
                s.host_says(HostClientEvent::ClipboardAck(source, ClipboardAck {
                    update_id: id, host_seq: 2, applied: true, reason: None,
                }));
            }
        }
        assert_eq!(s.pasted(), 0);
        assert_eq!(s.texts(), ["A", if mode == "normal" { "X" } else { "Y" }]);
        s.confirm(0);
        assert_eq!(s.pasted(), 0);
        s.confirm(1);
        assert_eq!(s.pasted(), usize::from(mode == "normal"));
        s.confirm(1);
        assert_eq!(s.pasted(), 0);
    }
}

#[cfg(deskpane_isolated_tests)]
fn busy_before_dequeue(app: &mut TestAppContext) {
    use deskpane_protocol::{FileClipboardUpdate, write_message};
    let rt = crate::transport::client::shared_runtime();
    for superseded in [false, true] {
        let mut s = Session::waiting(app);
        if !superseded {
            s.confirm(0);
            assert_eq!(s.pasted(), 1);
        }
        let (client, grant) = s.ctrl.read_with(s.app, |c, _| {
            (c.host_client.clone(), c.access.grant.clone().unwrap())
        });
        client.send(WireMessage::v1(MessageBody::ControlState(deskpane_protocol::ControlState {
            text_control_epoch: None,
            active: true, reason: "test".into(),
        })));
        assert_eq!(s.pasted(), 0);
        let files = WireMessage::v1(MessageBody::FileClipboardState { revision: 1, enabled: true });
        rt.block_on(write_message(&mut s.peer, &files)).unwrap();
        let files = loop {
            if let HostClientEvent::FileClipboardState(_, files) = s.next_event() {
                break files.unwrap();
            }
        };
        let frame = rt.block_on(async {
            tokio::time::timeout(Duration::from_secs(5), block_write(&client, &mut s.peer)).await.unwrap()
        });
        s.begun.extend_from_slice(&frame[..4]);
        s.clipboard.copy(2, "queued");
        s.ctrl.update(s.app, |c, _| {
            let held = c.hold_clipboard().unwrap();
            assert!(c.send_local_copy(&held));
        });
        assert_eq!(write_progress(&client), (1, false));
        let focus = busy_focus();
        if superseded {
            // A was pasted, then B was copied. Refusing A cannot withdraw B.
            s.tick();
        } else {
            // The user presses paste while the copy is still queued.
            s.shortcut();
        }
        assert_eq!(grant.is_live(), superseded);
        s.ctrl.read_with(s.app, |c, _| {
            assert_eq!(c.clipboard_controller.unconfirmed(), superseded);
            assert!(c.input_controller.paste_waiting_since().is_none());
            let message = if superseded { tr::paste_delivery_unconfirmed() } else { tr::paste_not_delivered() };
            assert_eq!(c.session_toast.as_ref().unwrap().message, message);
        });
        drop(focus);
        s.tick();
        assert_eq!(s.pasted(), 0);
        assert_eq!(s.texts(), if superseded { vec!["A", "queued"] } else { vec!["A"] });
        assert!(files.has_changed().is_ok());
        let offer = WireMessage::v1(MessageBody::FileClipboardUpdate(FileClipboardUpdate {
            update_id: "still-authorized".into(), source_device_id: "test".into(),
            host_seq: None, items: vec![], total_bytes: 0,
        }));
        client.send_file_clipboard(&files, offer.clone());
        rt.block_on(async {
            let read = tokio::time::timeout(Duration::from_secs(5), read_message(&mut s.peer));
            assert_eq!(read.await.unwrap().unwrap(), Some(offer));
        });
        s.confirm(0);
        assert_eq!(s.pasted(), 0);
        if !superseded {
            s.clipboard.copy(3, "fresh");
            s.shortcut();
            let fresh = s.ctrl.read_with(s.app, |c, _| c.clipboard_controller.pending_text_id().to_owned());
            assert!(client.cancel_pending_text(&grant, &fresh).is_none());
            assert_eq!(s.pasted(), 0);
            assert_eq!(s.texts(), ["A", "fresh"]);
            s.confirm(1);
            assert_eq!(s.pasted(), 1);
            s.confirm(1);
            assert_eq!(s.pasted(), 0);
        }
    }
}

#[cfg(deskpane_isolated_tests)]
fn busy_after_submission(app: &mut TestAppContext) {
    // The peer read all of A. Delivery is unknown until the ACK. If the
    // ACK itself triggers the busy check, only the shortcut was canceled.
    for acknowledged in [false, true] {
        let mut s = Session::waiting(app);
        let focus = busy_focus();
        if acknowledged {
            s.confirm(0);
        } else {
            s.tick();
        }
        s.ctrl.read_with(s.app, |c, _| {
            assert!(!c.clipboard_controller.unconfirmed());
            assert!(c.input_controller.paste_waiting_since().is_none());
            let message = if acknowledged { tr::paste_not_delivered() } else { tr::paste_delivery_unconfirmed() };
            assert_eq!(c.session_toast.as_ref().unwrap().message, message);
        });
        drop(focus);
        s.confirm(0);
        assert_eq!(s.pasted(), 0);
        s.over(2);
    }

    // The peer has only a prefix. The same cancellation must end the
    // stream without finishing the frame or appending queued text.
    partial_copy_ends_the_stream(app, |s| {
        s.shortcut();
        s.ctrl.read_with(s.app, |c, _| assert!(c.input_controller.paste_waiting_since().is_some()));
        let _focus = busy_focus();
        s.tick();
        s.ctrl.read_with(s.app, |c, _| {
            assert!(!c.clipboard_controller.unconfirmed());
            assert!(c.input_controller.paste_waiting_since().is_none());
        });
    });
}

// Block a non-copy frame in the 1024-byte duplex. The copy is still queued
// when the exclusive lock is taken. Draining through the marker proves pop ran.
#[cfg(deskpane_isolated_tests)]
fn busy_at_pop(app: &mut TestAppContext) {
    for before_regrant in [false, true] {
        let mut s = Session::waiting(app);
        s.confirm(0);
        assert_eq!(s.pasted(), 1);
        let (claim, grant, epoch) = s.ctrl.read_with(s.app, |c, _| {
            c.host_client.send(WireMessage::v1(MessageBody::ClipboardAck(ClipboardAck {
                update_id: "fence".into(), host_seq: 0, applied: false, reason: Some("x".repeat(8000)),
            })));
            (c.clipboard_owner.claim().unwrap().clone(), c.access.grant.clone().unwrap(),
                c.access.lease.generation())
        });
        s.begins_to_send();
        s.clipboard.copy(2, "queued");
        s.shortcut();
        let source = s.session_id;
        let id = s.ctrl.read_with(s.app, |c, _| {
            assert!(c.input_controller.paste_waiting_since().is_some());
            assert_eq!(c.clipboard_controller.paste.outcome(), Some(Paste::Wait));
            assert!(c.session_toast.is_none());
            c.clipboard_controller.pending_text_id().to_owned()
        });
        assert!(grant.is_live());
        let focus = std::fs::File::options().read(true).write(true)
            .open(crate::platform::profile_dir().join("clipboard-owner.focus")).unwrap();
        let focus = crate::model::clipboard_owner::hold_record(focus);
        assert!(matches!(claim.try_hold(), crate::model::clipboard_owner::Attempt::Busy));
        let mut expired = s.ctrl.read_with(s.app, |c, _| {
            crate::transport::client::shutdown::observe_timeout(&c.host_client)
        });
        assert_eq!(s.pasted(), 0);
        expired.try_recv().expect("expected actual permit timeout");
        assert!(!grant.is_live());
        assert_eq!(s.updates.len(), 1);
        drop(focus);
        assert!(claim.holds());
        if before_regrant {
            s.clipboard.copy(3, "gap");
        }
        s.tick();
        assert_eq!(s.pasted(), 0);
        s.ctrl.read_with(s.app, |c, _| {
            assert!(Arc::ptr_eq(&claim, c.clipboard_owner.claim().unwrap()));
            assert!(c.access.lease.permitted() && c.access.lease.generation() != epoch);
            assert!(c.access.grant.as_ref().unwrap().is_live());
            assert!(!c.clipboard_controller.unconfirmed());
            assert!(c.input_controller.paste_waiting_since().is_none());
            assert!(c.session_toast.as_ref().is_some_and(|t| t.message == tr::paste_not_delivered()));
        });
        let late = || HostClientEvent::ClipboardAck(source, ClipboardAck {
            update_id: id.clone(), host_seq: 2, applied: true, reason: None,
        });
        s.host_says(late());
        s.confirm(0);
        s.tick();
        assert_eq!(s.pasted(), 0);
        assert_eq!(s.updates.len(), 1);
        s.shortcut();
        assert_eq!(s.pasted(), 0);
        s.clipboard.copy(4, "fresh");
        s.tick();
        assert_eq!(s.pasted(), 0);
        assert!(s.texts() == ["A", "fresh"]);
        s.shortcut();
        s.host_says(late());
        s.confirm(0);
        assert_eq!(s.pasted(), 0);
        s.confirm(1);
        assert_eq!(s.pasted(), 1);
        s.confirm(1);
        s.tick();
        assert_eq!(s.pasted(), 0);
        assert!(s.texts() == ["A", "fresh"]);
        eprintln!("pop: gap_copy={before_regrant} grant_ended same_claim refusal no_replay fresh_once old_ack_blocked fresh_ack_once");
    }
}
