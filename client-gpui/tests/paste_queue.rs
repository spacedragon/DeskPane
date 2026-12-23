//! Drives the paste barrier through the real outbound queue into a real Host
//! session. The Host drops any input whose sequence does not increase, so what
//! it records is what a user would get.
use std::sync::Arc;

use deskpane_gpui::model::clipboard::{
    ClipboardRead, ClipboardSyncController, PasteKeyDecision, PasteSyncGate, Settled, route_key, settle_ack,
    settle_timeout,
};
use deskpane_gpui::model::input::InputSessionController;
use deskpane_host::config::{HostStore, PairedClient};
use deskpane_host::desktop::DesktopBackend;
use deskpane_host::desktop::mock::{MockDesktopBackend, RecordedInput};
use deskpane_host::session::{HostRuntime, handle_connection};
use deskpane_protocol::{
    Capabilities, ClipboardAck, ClipboardUpdate, ControlState, Hello, KeyCode,
    MAX_CLIPBOARD_TEXT_BYTES, MessageBody, MouseButton, Ping, PrioritizedOutboundQueue,
    WireMessage, encode_frame, read_message, write_message,
};
use tokio::io::DuplexStream;

struct Rig {
    _dir: tempfile::TempDir,
    desktop: Arc<MockDesktopBackend>,
    wire: DuplexStream,
    queue: PrioritizedOutboundQueue,
    input: InputSessionController,
    clip: ClipboardSyncController,
    gate: PasteSyncGate,
    count: i64,
    text: String,
    last_seq: u64,
    acks: Vec<ClipboardAck>,
    pings: u64,
}

impl Rig {
    async fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let store = HostStore::new(dir.path()).unwrap();
        let mut state = store.load_state().unwrap();
        state.paired_clients.push(PairedClient {
            client_id: "rig".into(),
            client_name: "Rig".into(),
            auth_token: "token".into(),
            clipboard_enabled: true,
            gamepad_enabled: false,
            gamepad_revision: 0,
            terminal_enabled: false,
            file_transfer_enabled: false,
            paired_at_unix: 1,
        });
        store.save_state(&state).unwrap();
        let desktop = Arc::new(MockDesktopBackend::default());
        desktop.set_clipboard_text("STALE").unwrap();
        let runtime = Arc::new(HostRuntime::new(store, state, desktop.clone(), false, None));
        let (mut wire, server) = tokio::io::duplex(256 * 1024);
        tokio::spawn(handle_connection(server, runtime));
        let hello = Hello {
            client_id: "rig".into(),
            client_name: "Rig".into(),
            auth_token: "token".into(),
            capabilities: Capabilities {
                keyboard: true,
                mouse_absolute: true,
                clipboard_text: true,
                control_state: true,
                ..Default::default()
            },
            session: None,
        };
        write_message(&mut wire, &WireMessage::v1(MessageBody::Hello(hello))).await.unwrap();
        read_message(&mut wire).await.unwrap().unwrap();
        let mut input = InputSessionController::default();
        input.set_host_state(true, true);
        input.set_video_signal_active(true);
        input.set_window_focused(true);
        let mut clip = ClipboardSyncController::new("rig".into(), 1);
        clip.set_session_connected(true, true, 1);
        let mut rig = Self {
            _dir: dir,
            desktop,
            wire,
            queue: PrioritizedOutboundQueue::default(),
            input,
            clip,
            gate: PasteSyncGate::default(),
            count: 1,
            text: String::new(),
            last_seq: 0,
            acks: Vec::new(),
            pings: 0,
        };
        for m in rig.input.set_user_control_enabled(true) {
            rig.queue.push(m);
        }
        assert!(matches!(rig.queue.pop().unwrap().body, MessageBody::ControlState(ControlState { active: true, .. })));
        let on = WireMessage::v1(MessageBody::ControlState(ControlState { active: true, reason: "user_toggle".into() }));
        write_message(&mut rig.wire, &on).await.unwrap();
        rig
    }

    fn copy(&mut self, text: &str) {
        self.count += 1;
        self.text = text.into();
        let text = self.text.clone();
        if let Some(m) = self.clip.poll_local_change(self.count, || Some(text)) {
            self.queue.push(m);
        }
    }

    fn key(&mut self, key: KeyCode, pressed: bool, repeat: bool) {
        self.key_with_read(key, pressed, repeat, Some(self.text.clone()));
    }

    fn key_with_read(&mut self, key: KeyCode, pressed: bool, repeat: bool, text: impl Into<ClipboardRead>) {
        let count = self.count;
        let routed = route_key(
            &mut self.clip, &mut self.gate, &mut self.input,
            (key, pressed, repeat), || count, || text,
        );
        if let Some(m) = routed.clipboard {
            self.queue.push(m);
        }
        if let PasteKeyDecision::SendNow(out) = routed.decision {
            out.into_iter().for_each(|m| { self.queue.push(m); });
        }
    }

    fn tap(&mut self, key: KeyCode) {
        self.key(key, true, false);
        self.key(key, false, false);
    }

    fn pointer(&mut self, msgs: Vec<WireMessage>) {
        for m in self.gate.on_sequenced_input(msgs) {
            self.queue.push(m);
        }
    }

    fn send(&mut self, settled: Settled) {
        settled.input.into_iter().chain(settled.clipboard).for_each(|m| { self.queue.push(m); });
    }

    fn settle(&mut self, ack: &ClipboardAck) -> Settled {
        settle_ack(&mut self.clip, &mut self.gate, &mut self.input, ack)
    }

    fn ack(&mut self, ack: &ClipboardAck) {
        let settled = self.settle(ack);
        self.send(settled);
    }

    fn reject(&mut self) {
        let id = self.clip.in_flight_update_id().unwrap().to_owned();
        self.queue.clear_clipboard_updates();
        self.ack(&ClipboardAck { update_id: id, host_seq: 0, applied: false, reason: Some("test".into()) });
    }

    fn expire(&mut self, now: std::time::Instant) -> bool {
        let Some(settled) = self.clip.expire_stalled_update(now, &mut self.gate, &mut self.input) else {
            return false;
        };
        self.send(settled);
        true
    }

    fn timeout(&mut self) {
        let settled = settle_timeout(&mut self.clip, &mut self.gate, &mut self.input);
        self.send(settled);
    }

    /// Writes everything unsent, checks sequence order, and waits until the
    /// Host handled it. Its clipboard ACKs are kept, not delivered.
    async fn flush(&mut self) {
        while let Some(m) = self.queue.pop() {
            if let MessageBody::InputEvent(ev) = &m.body {
                assert!(ev.seq > self.last_seq, "{} after {}: {:?}", ev.seq, self.last_seq, ev.event);
                self.last_seq = ev.seq;
            }
            write_message(&mut self.wire, &m).await.unwrap();
        }
        self.pings += 1;
        let ping = Ping { seq: self.pings, sent_at_ms: 0 };
        write_message(&mut self.wire, &WireMessage::v1(MessageBody::Ping(ping))).await.unwrap();
        loop {
            match read_message(&mut self.wire).await.unwrap().unwrap().body {
                MessageBody::ClipboardAck(a) => self.acks.push(a),
                MessageBody::Pong(p) if p.seq == self.pings => break,
                _ => {}
            }
        }
    }

    fn next_ack(&mut self) {
        let ack = self.acks.remove(0);
        assert!(ack.applied, "{ack:?}");
        self.ack(&ack);
    }

    fn keys(&self) -> Vec<(KeyCode, bool)> {
        self.desktop.recorded_inputs().iter().filter_map(|i| match i {
            RecordedInput::Key { key, pressed, .. } => Some((*key, *pressed)),
            _ => None,
        }).collect()
    }

    /// Whether Control was down at each press of `key`.
    fn shortcut_modifiers(&self, key: KeyCode) -> Vec<bool> {
        let mut control = false;
        self.keys().into_iter().filter_map(|(k, pressed)| {
            if k == ControlLeft {
                control = pressed;
            }
            (k == key && pressed).then_some(control)
        }).collect()
    }

    fn host_text(&self) -> String {
        self.desktop.get_clipboard_text().unwrap().unwrap()
    }
}

use KeyCode::{AltLeft, ControlLeft, Delete, KeyA, KeyV};

#[tokio::test]
async fn releases_pointer_and_buttons_between_paste_press_and_release_all_arrive_in_order() {
    let mut r = Rig::new().await;
    r.copy("新值 🚀");
    r.key(ControlLeft, true, false);
    r.key(KeyV, true, false);
    r.key(ControlLeft, false, false);
    let mv = r.input.handle_mouse_move_abs(0.2, 0.3).unwrap();
    r.pointer(vec![mv]);
    let down = r.input.handle_mouse_button(MouseButton::Left, true, Some((0.4, 0.5)));
    r.pointer(down);
    r.key(KeyV, false, false);
    let up = r.input.handle_mouse_button(MouseButton::Left, false, None);
    r.pointer(up);
    r.flush().await;
    assert_eq!(r.keys(), [(ControlLeft, true)], "nothing passes the paste");
    r.next_ack();
    r.flush().await;
    assert_eq!(r.keys(), [(ControlLeft, true), (KeyV, true), (ControlLeft, false), (KeyV, false)]);
    let buttons = r.desktop.recorded_inputs().iter()
        .filter(|i| matches!(i, RecordedInput::MouseButton { .. })).count();
    assert_eq!(buttons, 2);
    assert_eq!(r.host_text(), "新值 🚀");
}

#[tokio::test]
async fn a_cancelled_paste_keeps_the_modifier_of_the_shortcuts_after_it() {
    for timeout in [false, true] {
        let mut r = Rig::new().await;
        r.key(ControlLeft, true, false);
        r.copy("never arrives");
        r.tap(KeyV);
        r.tap(KeyA); // Ctrl+A: must not turn into a typed "a".
        r.key(ControlLeft, false, false);
        if timeout { r.queue.clear_clipboard_updates(); r.timeout() } else { r.reject() }
        r.flush().await;
        assert_eq!(r.keys(), [(ControlLeft, true), (KeyA, true), (KeyA, false), (ControlLeft, false)]);
        assert_eq!(r.host_text(), "STALE");
    }
}

#[tokio::test]
async fn a_held_paste_key_stays_cancelled_and_the_next_press_retries_with_the_modifier() {
    for timeout in [false, true] {
        let mut r = Rig::new().await;
        r.key(ControlLeft, true, false);
        r.copy("same value");
        r.key(KeyV, true, false);
        r.key(KeyV, true, true); // Auto-repeat while waiting.
        if timeout { r.queue.clear_clipboard_updates(); r.timeout() } else { r.reject() }
        r.key(KeyV, true, true); // And after the cancellation.
        r.flush().await;
        assert!(!r.keys().contains(&(KeyV, true)), "pasted a stale value: {:?}", r.keys());
        r.key(KeyV, false, false);

        // Ctrl never went up. The clipboard did not change either.
        r.tap(KeyV);
        r.flush().await;
        assert!(!r.keys().contains(&(KeyV, true)), "retry did not wait");
        r.next_ack();
        r.flush().await;
        assert_eq!(r.host_text(), "same value");
        let keys = r.keys();
        let paste = keys.iter().position(|k| *k == (KeyV, true)).expect("retry pastes");
        let ctrl = keys[..paste].iter().rev().find(|k| k.0 == ControlLeft);
        assert_eq!(ctrl, Some(&(ControlLeft, true)), "typed a bare v: {keys:?}");
    }
}

#[tokio::test]
async fn every_paste_runs_against_its_own_confirmed_copy() {
    let mut r = Rig::new().await;
    r.key(ControlLeft, true, false);
    r.copy("one");
    r.tap(KeyV);
    r.flush().await; // "one" is on the wire, its ACK is not here yet.
    r.copy("two");
    r.tap(KeyV);
    r.tap(KeyV);
    r.copy("three");
    r.tap(KeyV);
    r.key(ControlLeft, false, false);
    r.flush().await;
    assert_eq!(r.host_text(), "one", "a later copy must not overtake a waiting paste");
    let mut seen = Vec::new();
    while !r.acks.is_empty() {
        r.desktop.clear_recorded_inputs();
        let ack = r.acks.remove(0);
        // Input first, then look before the next copy is written.
        let settled = r.settle(&ack);
        for m in settled.input { r.queue.push(m); }
        r.flush().await;
        seen.push((r.host_text(), r.keys().iter().filter(|k| **k == (KeyV, true)).count()));
        if let Some(m) = settled.clipboard { r.queue.push(m); }
        r.flush().await;
    }
    assert_eq!(seen, [("one".into(), 1), ("two".into(), 2), ("three".into(), 1)]);
    assert!(!r.gate.is_active() && !r.clip.has_pending_ack());
}

#[tokio::test]
async fn a_remote_update_does_not_let_the_next_copy_overtake_a_waiting_paste() {
    let mut r = Rig::new().await;
    r.key(ControlLeft, true, false);
    r.copy("one");
    r.tap(KeyV);
    r.flush().await;
    let remote = deskpane_protocol::ClipboardUpdate {
        update_id: "remote".into(), source_device_id: "host".into(), host_seq: None, text: "host".into(),
    };
    r.count += 1;
    let count = r.count;
    r.clip.handle_remote_update(&remote, |_| count);
    r.copy("two");
    r.flush().await;
    assert_eq!(r.host_text(), "one");
    r.next_ack();
    r.flush().await;
    assert!(r.keys().contains(&(KeyV, true)));
}

#[tokio::test]
async fn losing_focus_while_waiting_sends_only_the_release() {
    let mut r = Rig::new().await;
    r.key(ControlLeft, true, false);
    r.flush().await;
    r.copy("late");
    r.key(KeyV, true, false);
    r.key(ControlLeft, false, false);
    r.gate.invalidate();
    for m in r.input.set_window_focused(false) { r.queue.push(m); }
    r.flush().await;
    r.input.set_window_focused(true);
    r.key(KeyV, true, true);
    r.next_ack();
    r.flush().await;
    assert_eq!(r.keys(), [(ControlLeft, true), (ControlLeft, false)]);
}

#[tokio::test]
async fn a_secure_attention_sequence_waits_behind_a_paste() {
    let mut r = Rig::new().await;
    r.copy("value");
    r.key(ControlLeft, true, false);
    r.tap(KeyV);
    r.key(ControlLeft, false, false);
    let cad = r.input.build_ctrl_alt_del();
    r.pointer(cad);
    r.flush().await;
    r.next_ack();
    r.flush().await;
    assert_eq!(r.keys()[1..4], [(KeyV, true), (KeyV, false), (ControlLeft, false)]);
    assert_eq!(r.keys()[4..7], [(ControlLeft, true), (AltLeft, true), (Delete, true)]);
}

#[tokio::test]
async fn a_paste_behind_a_cancelled_one_still_waits_for_its_own_copy() {
    for timeout in [false, true] {
        let mut r = Rig::new().await;
        r.key(ControlLeft, true, false);
        r.copy("lost");
        r.tap(KeyV);
        r.copy("second");
        r.tap(KeyV);
        r.key(ControlLeft, false, false);
        if timeout { r.queue.clear_clipboard_updates(); r.timeout() } else { r.reject() }
        r.flush().await;
        assert_eq!(r.keys(), [(ControlLeft, true)]);
        assert_eq!(r.host_text(), "second", "sent once the first one is settled");
        r.next_ack();
        r.flush().await;
        assert_eq!(r.keys(), [(ControlLeft, true), (KeyV, true), (KeyV, false), (ControlLeft, false)]);
    }
}

#[tokio::test]
async fn a_late_ack_of_a_timed_out_copy_does_not_confirm_the_retry() {
    let mut r = Rig::new().await;
    r.key(ControlLeft, true, false);
    r.copy("value");
    r.tap(KeyV);
    r.flush().await;
    let late = r.acks.remove(0);
    r.timeout();
    r.tap(KeyV);
    r.ack(&late);
    r.flush().await;
    assert_eq!(r.keys(), [(ControlLeft, true)]);
    r.next_ack();
    r.flush().await;
    assert_eq!(r.keys(), [(ControlLeft, true), (KeyV, true), (KeyV, false)]);
}

#[tokio::test]
async fn a_lost_ack_does_not_hold_back_later_copies_forever() {
    let mut r = Rig::new().await;
    r.copy("lost");
    r.queue.clear_clipboard_updates();
    r.copy("next");
    let now = std::time::Instant::now();
    assert!(!r.expire(now));
    assert!(r.expire(now + std::time::Duration::from_secs(3)));
    r.flush().await;
    assert_eq!(r.host_text(), "next");
}

#[tokio::test]
async fn command_v_retries_with_command_still_held() {
    let mut r = Rig::new().await;
    r.key(KeyCode::MetaLeft, true, false);
    r.copy("value");
    r.tap(KeyV);
    r.reject();
    r.tap(KeyV);
    r.key(KeyCode::MetaLeft, false, false);
    r.flush().await;
    r.next_ack();
    r.flush().await;
    assert_eq!(r.keys(), [(ControlLeft, true), (KeyV, true), (KeyV, false), (ControlLeft, false)]);
}

#[tokio::test]
async fn a_late_ack_does_not_revive_a_paste_key_that_is_still_down() {
    let mut r = Rig::new().await;
    r.key(ControlLeft, true, false);
    r.copy("value");
    r.key(KeyV, true, false);
    r.flush().await;
    let late = r.acks.remove(0);
    r.timeout();
    r.key(KeyV, true, true);
    r.ack(&late);
    r.key(KeyV, true, true);
    r.tap(KeyA);
    r.flush().await;
    assert_eq!(r.keys(), [(ControlLeft, true), (KeyA, true), (KeyA, false)]);
    assert!(r.acks.is_empty() && !r.gate.is_active(), "a held key writes nothing");

    r.key(KeyV, false, false);
    r.tap(KeyV);
    r.key(ControlLeft, false, false);
    r.flush().await;
    r.next_ack();
    r.flush().await;
    // The bare release of V ends the press that was withheld.
    assert_eq!(r.keys()[3..], [(KeyV, false), (KeyV, true), (KeyV, false), (ControlLeft, false)]);
}

#[tokio::test]
async fn background_expiry_cancels_only_the_old_paste_before_promoting_the_next_copy() {
    let mut r = Rig::new().await;
    r.copy("first");
    let sent = r.clip.last_synced_at.unwrap();
    r.flush().await;
    let late = r.acks.remove(0);
    // The paste starts just before the background timeout, while the Host ACK is withheld.
    assert!(!r.expire(sent + std::time::Duration::from_millis(1900)));
    r.key(ControlLeft, true, false);
    r.tap(KeyV);
    r.tap(KeyA);
    r.copy("second");
    r.tap(KeyV);
    r.key(ControlLeft, false, false);
    assert!(r.expire(sent + std::time::Duration::from_secs(2)));
    assert_eq!(r.gate.bound_update_id(), r.clip.in_flight_update_id());
    r.flush().await;
    assert_eq!(r.host_text(), "second");
    r.ack(&late);
    r.flush().await;
    assert_eq!(r.keys(), [(ControlLeft, true), (KeyA, true), (KeyA, false)]);
    assert_eq!(r.gate.bound_update_id(), r.clip.in_flight_update_id());
    r.next_ack();
    r.flush().await;
    assert_eq!(r.keys()[3..], [(KeyV, true), (KeyV, false), (ControlLeft, false)]);
}

#[tokio::test]
async fn failed_reread_keeps_the_retry_until_recovery_and_confirmation() {
    for (modifier, timeout) in [(ControlLeft, false), (KeyCode::MetaLeft, true)] {
        let mut r = Rig::new().await;
        r.copy("local");
        r.key(modifier, true, false);
        r.tap(KeyV);
        if timeout {
            r.queue.clear_clipboard_updates();
            r.timeout();
        } else {
            r.reject();
        }
        r.key(modifier, false, false);
        r.key(modifier, true, false);
        for _ in 0..2 {
            r.key_with_read(KeyV, true, false, None);
            r.key(KeyV, true, true);
            r.key(KeyV, false, false);
        }
        r.tap(KeyA);
        r.flush().await;
        assert_eq!(r.host_text(), "STALE");
        assert!(!r.keys().contains(&(KeyV, true)), "{:?}", r.keys());
        let keys = r.keys();
        let a = keys.iter().position(|k| *k == (KeyA, true)).unwrap();
        assert_eq!(keys[..a].iter().rev().find(|k| k.0 == ControlLeft), Some(&(ControlLeft, true)));
        r.tap(KeyV);
        r.key(modifier, false, false);
        r.flush().await;
        assert_eq!(r.host_text(), "local");
        assert!(!r.keys().contains(&(KeyV, true)));
        r.next_ack();
        r.flush().await;
        assert_eq!(r.keys().iter().filter(|k| **k == (KeyV, true)).count(), 1);
        assert_eq!(r.keys().last(), Some(&(ControlLeft, false)));
    }
}

#[tokio::test]
async fn takeover_and_reconnect_allow_intentional_remote_paste_without_local_text_sync() {
    for reconnect in [false, true] {
        let mut r = Rig::new().await;
        r.copy("rejected");
        r.reject();
        if reconnect {
            r.clip.set_session_connected(false, false, r.count);
            r.clip.set_session_connected(true, true, 0);
        } else {
            r.clip.set_controlling(false, r.count);
            r.copy("private while viewing");
            r.clip.set_controlling(true, 0);
        }
        // Linux without a native text bridge reports a constant zero and no text.
        r.count = 0;
        r.key(ControlLeft, true, false);
        r.key_with_read(KeyV, true, false, None);
        r.key(KeyV, false, false);
        r.key(ControlLeft, false, false);
        r.flush().await;
        assert_eq!(r.host_text(), "STALE");
        assert!(r.acks.is_empty());
        assert_eq!(r.keys(), [(ControlLeft, true), (KeyV, true), (KeyV, false), (ControlLeft, false)]);
    }
}

#[tokio::test]
async fn a_gate_match_alone_cannot_release_a_paste_after_the_write_was_retired() {
    let mut r = Rig::new().await;
    r.copy("retired");
    r.key(ControlLeft, true, false);
    r.tap(KeyV);
    r.flush().await;
    let late = r.acks.remove(0);
    // Even if the gate still matches, the old ACK no longer belongs to an active write.
    r.clip.on_update_timeout(&late.update_id);
    r.copy("current");
    r.flush().await;
    let stale = r.settle(&late);
    assert!(stale.input.is_empty() && stale.clipboard.is_none() && !stale.restart_timer);
    assert_eq!(r.gate.bound_update_id(), Some(late.update_id.as_str()));
}

#[tokio::test]
async fn busy_first_poll_retries_the_same_copy_before_paste() {
    let mut r = Rig::new().await;
    r.count += 1;
    r.text = "after polling".into();
    assert!(r.clip.poll_local_change(r.count, || ClipboardRead::Busy).is_none());
    let update = r.clip.poll_local_change(r.count, || Some(r.text.clone()))
        .expect("the first failed read must not consume this change");
    r.queue.push(update);
    r.key(ControlLeft, true, false);
    r.tap(KeyV);
    r.flush().await;
    assert_eq!(r.host_text(), "after polling");
    assert!(!r.keys().contains(&(KeyV, true)));
    r.next_ack();
    r.flush().await;
    assert!(r.keys().contains(&(KeyV, true)));
}

#[tokio::test]
async fn busy_first_paste_cancels_the_stroke_and_retries_on_next_paste() {
    let mut r = Rig::new().await;
    r.count += 1;
    r.text = "after paste".into();
    r.key(ControlLeft, true, false);
    r.key_with_read(KeyV, true, false, ClipboardRead::Busy);
    r.key(KeyV, true, true);
    r.key(KeyV, false, false);
    r.flush().await;
    assert!(!r.keys().contains(&(KeyV, true)), "pasted stale Host text");
    r.tap(KeyV);
    r.flush().await;
    assert_eq!(r.host_text(), "after paste");
    assert!(!r.keys().contains(&(KeyV, true)));
    r.next_ack();
    r.flush().await;
    assert_eq!(r.keys().iter().filter(|k| **k == (KeyV, true)).count(), 1);
}

#[tokio::test]
async fn busy_second_copy_never_binds_a_paste_to_the_first_ack() {
    let mut r = Rig::new().await;
    r.copy("first");
    r.flush().await;
    let old = r.acks.remove(0);
    r.count += 1;
    r.text = "second".into();
    assert!(r.clip.poll_local_change(r.count, || ClipboardRead::Busy).is_none());
    r.key(ControlLeft, true, false);
    r.key_with_read(KeyV, true, false, ClipboardRead::Busy);
    r.key(KeyV, false, false);
    r.tap(KeyV);
    r.ack(&old);
    r.flush().await;
    assert!(!r.keys().contains(&(KeyV, true)), "old ACK released a new paste");
    assert_eq!(r.host_text(), "second");
    r.ack(&old);
    r.flush().await;
    assert!(!r.keys().contains(&(KeyV, true)));
    r.next_ack();
    r.flush().await;
    assert_eq!(r.keys().iter().filter(|k| **k == (KeyV, true)).count(), 1);
}

#[tokio::test]
async fn confirmed_non_text_or_a_new_grant_allows_intentional_remote_paste() {
    for new_grant in [false, true] {
        let mut r = Rig::new().await;
        r.count += 1;
        assert!(r.clip.poll_local_change(r.count, || ClipboardRead::Busy).is_none());
        if new_grant {
            r.clip.set_controlling(false, r.count);
            r.clip.set_controlling(true, r.count);
        } else {
            assert!(r.clip.poll_local_change(r.count, || ClipboardRead::Ready(None)).is_none());
        }
        r.key(ControlLeft, true, false);
        r.tap(KeyV);
        r.key(ControlLeft, false, false);
        r.flush().await;
        assert_eq!(r.host_text(), "STALE");
        assert!(r.acks.is_empty());
        assert_eq!(r.keys(), [(ControlLeft, true), (KeyV, true), (KeyV, false), (ControlLeft, false)]);
    }
}

/// Quotes and backslashes take two bytes in JSON, so this fits 64 KiB but not a frame.
fn too_large_once_encoded() -> String {
    "\"".repeat(MAX_CLIPBOARD_TEXT_BYTES)
}

#[tokio::test]
async fn a_rejected_copy_never_pastes_the_old_host_text() {
    let oversized = [
        "x".repeat(MAX_CLIPBOARD_TEXT_BYTES + 1),
        "中".repeat(MAX_CLIPBOARD_TEXT_BYTES / 3 + 1),
        too_large_once_encoded(),
        "before\0after".into(),
    ];
    for (modifier, polled) in [(ControlLeft, true), (ControlLeft, false), (KeyCode::MetaLeft, true)] {
        for text in &oversized {
            let mut r = Rig::new().await;
            if polled {
                r.copy(text);
                assert!(r.clip.take_rejection_notice().is_some());
            } else {
                // The paste itself is the first to see this copy.
                r.count += 1;
                r.text = text.clone();
            }
            r.key(modifier, true, false);
            for _ in 0..3 {
                r.key(KeyV, true, false);
                assert!(r.clip.take_rejection_notice().is_some(), "every attempt says why");
                r.key(KeyV, true, true);
                r.key(KeyV, false, false);
                assert!(r.clip.take_rejection_notice().is_none(), "repeats say nothing");
            }
            r.tap(KeyA);
            r.key(modifier, false, false);
            r.flush().await;
            assert_eq!(r.host_text(), "STALE");
            assert!(r.acks.is_empty());
            assert!(!r.keys().contains(&(KeyV, true)), "pasted old text: {:?}", r.keys());
            assert_eq!(r.shortcut_modifiers(KeyA), [true], "{:?}", r.keys());
            assert_eq!(r.keys().last(), Some(&(ControlLeft, false)));

            // The next copy works at once.
            r.copy("短文本 🚀");
            r.key(modifier, true, false);
            r.tap(KeyV);
            assert!(r.clip.take_rejection_notice().is_none());
            r.flush().await;
            assert!(!r.keys().contains(&(KeyV, true)));
            r.next_ack();
            r.key(modifier, false, false);
            r.flush().await;
            assert_eq!(r.host_text(), "短文本 🚀");
            assert_eq!(r.shortcut_modifiers(KeyV), [true]);
        }
    }
}

#[tokio::test]
async fn a_late_ack_of_the_copy_before_a_rejected_one_releases_only_its_own_paste() {
    for pasted_before in [false, true] {
        let mut r = Rig::new().await;
        r.copy("first");
        r.key(ControlLeft, true, false);
        if pasted_before {
            r.tap(KeyV);
        }
        r.flush().await;
        r.copy(&too_large_once_encoded());
        r.tap(KeyV);
        r.key(KeyV, true, false);
        r.key(KeyV, true, true);
        r.next_ack();
        r.key(KeyV, true, true);
        r.key(KeyV, false, false);
        r.tap(KeyV);
        r.key(ControlLeft, false, false);
        r.flush().await;
        let presses = r.keys().iter().filter(|k| **k == (KeyV, true)).count();
        assert_eq!(presses, usize::from(pasted_before), "{:?}", r.keys());
        assert_eq!(r.keys().last(), Some(&(ControlLeft, false)));
        assert_eq!(r.host_text(), "first");
    }
}

#[tokio::test]
async fn a_newer_remote_copy_files_or_a_new_grant_end_a_rejection() {
    for case in 0..5 {
        let mut r = Rig::new().await;
        r.copy(&too_large_once_encoded());
        match case {
            0 => {
                r.desktop.simulate_local_clipboard_copy("remote 远端");
                r.flush().await;
                let update = ClipboardUpdate {
                    update_id: "remote".into(),
                    source_device_id: "host".into(),
                    host_seq: Some(1),
                    text: "remote 远端".into(),
                };
                r.count += 1;
                let count = r.count;
                assert!(r.clip.try_handle_remote_update(&update, |_| Some(count)).is_some());
            }
            1 => {
                // An image or files, copied locally on purpose.
                r.count += 1;
                assert!(r.clip.poll_local_change(r.count, || ClipboardRead::Ready(None)).is_none());
            }
            2 => r.clip.forget_unsynced_copy(), // the Host offered copied files
            3 => {
                r.clip.set_controlling(false, r.count);
                r.clip.set_controlling(true, r.count);
            }
            _ => {
                r.clip.set_enabled(false, r.count);
                r.clip.set_enabled(true, r.count);
            }
        }
        r.key(ControlLeft, true, false);
        r.tap(KeyV);
        r.key(ControlLeft, false, false);
        r.flush().await;
        assert_eq!(
            r.keys(),
            [(ControlLeft, true), (KeyV, true), (KeyV, false), (ControlLeft, false)],
            "case {case}"
        );
    }
}

/// The largest text made of `unit` whose real update still fits one frame.
fn largest_fitting(unit: &str) -> String {
    let fits = |n: usize| {
        let update = ClipboardUpdate {
            update_id: uuid::Uuid::nil().to_string(),
            source_device_id: "rig".into(),
            host_seq: None,
            text: unit.repeat(n),
        };
        encode_frame(&WireMessage::v1(MessageBody::ClipboardUpdate(update))).is_ok()
    };
    let (mut lo, mut hi) = (0, MAX_CLIPBOARD_TEXT_BYTES + 1);
    while hi - lo > 1 {
        let mid = (lo + hi) / 2;
        if fits(mid) { lo = mid } else { hi = mid }
    }
    unit.repeat(lo)
}

#[tokio::test]
async fn the_largest_text_that_fits_is_pasted_and_one_more_unit_is_not() {
    // Plain, three and four byte characters meet the 64 KiB limit. The others
    // grow when encoded and meet the frame limit first.
    for unit in ["a", "中", "🚀", "\"", "\n", "\u{1}", "中\\\"\\\""] {
        let text = largest_fitting(unit);
        let mut r = Rig::new().await;
        r.key(ControlLeft, true, false);
        r.copy(&text);
        r.tap(KeyV);
        r.flush().await;
        assert!(!r.keys().contains(&(KeyV, true)));
        assert_eq!(r.acks.len(), 1, "{unit:?}: {} bytes were not sent", text.len());
        r.next_ack();
        r.flush().await;
        assert!(r.host_text() == text, "{unit:?}");
        assert_eq!(r.shortcut_modifiers(KeyV), [true], "{unit:?}");

        r.copy(&format!("{text}{unit}"));
        r.tap(KeyV);
        r.flush().await;
        assert!(r.acks.is_empty() && r.host_text() == text, "{unit:?}");
        assert_eq!(r.shortcut_modifiers(KeyV), [true], "{unit:?}: pasted the old text");
    }
}
