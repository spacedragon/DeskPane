//! No window, runtime, native board, file claim or transport connection.
use super::*;
use crate::bridge::{ClipboardText, NativeBridge};
use deskpane_protocol::{ClipboardAck, MessageBody};

#[derive(Default)]
struct Board {
    count: i64,
    writes: Vec<String>,
}

impl LocalClipboard for Board {
    fn pending(&mut self) -> Option<i64> { None }
    fn change_count(&mut self) -> i64 { self.count }
    fn read_text(&mut self) -> ClipboardText { ClipboardText::Text("local".into()) }
    fn write_text(&mut self, text: &str) -> Option<i64> {
        self.writes.push(text.to_owned());
        self.count += 1;
        Some(self.count)
    }
}

struct Ui {
    client: HostSessionClient,
    events: async_channel::Receiver<HostClientEvent>,
    input: InputSessionController,
    enabled: bool,
    epoch: u64,
    state: AccessState,
    board: Board,
    clip: ClipboardSyncController,
    files: FileClipboardController,
    owner: ClipboardOwner,
}

impl TextEvents for Ui {
    type Hold = ();
    fn access(&mut self) -> Access<'_> {
        Access {
            allowed: self.clip.connected && self.clip.enabled && self.enabled && self.input.has_control(),
            focused: self.input.window_focused,
            client: &self.client, state: &mut self.state, clip: &mut self.clip,
            files: &mut self.files, local: &mut self.board, owner: &mut self.owner, host: Some("host"),
        }
    }

    fn control_sender(&self) -> (&HostSessionClient, &InputSessionController) {
        (&self.client, &self.input)
    }
    fn control_inputs(&mut self) -> Option<(&mut InputSessionController, &mut bool)> {
        Some((&mut self.input, &mut self.enabled))
    }

    fn refresh(&mut self) {
        let mut access = self.access();
        access.sync_grant();
        // The same owner holds this in-memory board for the whole test.
        if access.granted() { access.begin(); }
    }

    fn hold_for_text(&mut self, _: &ClipboardUpdate) -> Option<()> {
        self.refresh();
        self.state.lease.permitted().then_some(())
    }

    fn text_written(&mut self) {}
    // settle_paste checks access even without a pending shortcut.
    fn text_answered(&mut self) { self.refresh(); }
}

impl Ui {
    fn connected(policy: Option<u64>) -> Self {
        let (client, events) = HostSessionClient::memory_text_session(policy);
        let mut input = InputSessionController::default();
        input.set_host_state(true, true);
        let mut clip = ClipboardSyncController::new("client".into(), 0);
        clip.set_session_connected(true, true, 0);
        Self {
            client, events, input, enabled: true, epoch: 1, clip, state: AccessState::default(),
            board: Board::default(), files: FileClipboardController::new("client".into(), 0),
            owner: ClipboardOwner::new(None),
        }
    }

    fn reporting(policy: Option<u64>) -> Self {
        let mut ui = Self::connected(policy);
        ui.client.memory_welcome(true, Some(ui.epoch));
        ui.state.observed_control = Some((1, ui.epoch));
        ui
    }

    fn new(policy: Option<u64>) -> Self {
        let mut ui = Self::reporting(policy);
        ui.input.set_video_signal_active(true);
        ui.local(true);
        assert!(matches!(&ui.client.memory_sent()[..], [MessageBody::ControlState(s)]
            if s.active && s.text_control_epoch == Some(ui.epoch)));
        ui.receive("initial", 1);
        ui.drain();
        ui.expect(&["initial"]);
        ui
    }

    fn receive(&self, name: &str, seq: u64) {
        self.client.memory_receive(MessageBody::ClipboardUpdate(ClipboardUpdate {
            source_device_id: "host".into(), update_id: name.into(), text: name.into(), host_seq: Some(seq),
        }));
    }

    fn host(&mut self, active: bool) {
        if !active { self.epoch += 1; }
        self.client.memory_receive(MessageBody::ControlState(ControlState {
            text_control_epoch: Some(if active { self.epoch } else { 0 }), active, reason: "host".into(),
        }));
    }

    fn local(&mut self, active: bool) {
        let msgs = self.input.set_user_control_enabled(active);
        self.send_control(msgs);
    }

    fn signal(&mut self, active: bool) {
        let msgs = self.input.set_video_signal_active(active);
        self.send_control(msgs);
        self.refresh();
    }

    // The order in set_clipboard_sync, without the settings store.
    fn toggle(&mut self, enabled: bool) {
        let msg = self.clip.set_enabled(enabled, self.board.change_count()).unwrap();
        self.send_control(vec![msg]);
    }

    fn queued_toggle(&mut self, enabled: bool) {
        self.toggle(enabled);
        assert!(matches!(&self.client.memory_sent()[..],
            [MessageBody::ClipboardToggle(toggle)] if toggle.enabled == enabled));
    }

    fn drain(&mut self) {
        while let Ok(event) = self.events.try_recv() {
            if self.text_event(event).is_some() {
                self.refresh(); // sync_native_control_hooks
            }
        }
    }

    fn expect(&mut self, expected: &[&str]) {
        let acks: Vec<_> = self.client.memory_sent().into_iter().filter_map(|body| match body {
            MessageBody::ClipboardAck(ack) if ack.applied => Some(ack.update_id),
            MessageBody::ControlState(_) => None,
            _ => panic!("unexpected message"),
        }).collect();
        let writes = std::mem::take(&mut self.board.writes);
        assert!(writes == expected && acks == expected, "writes={writes:?}, ACKs={acks:?}, expected={expected:?}");
    }

    fn copy(&mut self) -> String {
        self.board.count += 1;
        let Some(crate::model::clipboard::News::Text(Ok(msg))) = self.clip.poll(&mut self.board)
            else { panic!() };
        assert!(self.client.send_clipboard_text(self.state.grant.as_ref().unwrap(), msg));
        let sent = self.client.memory_sent();
        let [MessageBody::ClipboardUpdate(update)] = &sent[..] else { panic!() };
        update.update_id.clone()
    }

    fn ack(&self, update_id: String, host_seq: u64) {
        self.client.memory_receive(MessageBody::ClipboardAck(ClipboardAck {
            update_id, host_seq, applied: true, reason: None,
        }));
    }
}

#[test]
fn view_only_outlasts_the_host_pause() {
    NativeBridge::isolate_test_process();
    for policy in [Some(1), None] {
        for caught_up in [true, false] {
            let mut ui = Ui::new(policy);
            ui.host(false);
            ui.local(false);
            ui.host(true);
            if caught_up { ui.drain(); }
            assert!(!ui.state.lease.permitted());
            ui.receive("paused", 2);
            ui.local(true);
            if !caught_up { ui.receive("before confirmation", 3); }
            ui.drain();
            ui.expect(&[]);
            assert_eq!(ui.clip.last_confirmed_host_seq, 1);
            ui.receive("fresh", 3);
            ui.drain();
            ui.expect(&["fresh"]);
            assert!(ui.state.lease.permitted());
        }
    }
}

#[test]
fn backlogged_control_does_not_revoke_fresh_text() {
    NativeBridge::isolate_test_process();
    for policy in [Some(1), None] {
        let mut ui = Ui::new(policy);
        ui.receive("old", 2);
        ui.host(false);
        ui.host(true);
        ui.receive("between", 3);
        ui.host(false);
        ui.host(true);
        ui.receive("before confirmation", 4);
        // A tick before the first pause is consumed cannot claim the
        // final generation, nor can a pause copied from another session.
        ui.refresh();
        assert!(!ui.state.lease.permitted());
        ui.drain();
        let other = HostClientEvent::ControlStateChanged(2, 2, ControlState {
            text_control_epoch: None,
            active: false, reason: "other".into(),
        });
        assert!(ui.text_event(other).is_none());
        assert!(ui.state.lease.permitted());
        ui.expect(&[]);
        assert_eq!(ui.clip.last_confirmed_host_seq, 1);
        ui.receive("fresh", 4);
        ui.drain();
        ui.expect(&["fresh"]);
        assert_eq!(ui.clip.last_confirmed_host_seq, 4);
    }
}

#[test]
fn a_backlogged_answer_cannot_claim_new_control() {
    NativeBridge::isolate_test_process();
    for policy in [Some(1), None] {
        let mut ui = Ui::new(policy);
        let old = ui.copy();
        ui.ack(old.clone(), 2);
        ui.host(false);
        ui.host(true);
        ui.receive("before confirmation", 3);
        let answer = ui.events.try_recv().unwrap();
        ui.text_event(answer);
        assert_eq!(ui.clip.last_confirmed_host_seq, 1);
        ui.drain();
        ui.expect(&[]);
        assert_eq!(ui.clip.last_confirmed_host_seq, 1);
        ui.receive("fresh", 3);
        ui.drain();
        ui.expect(&["fresh"]);
        assert!(!ui.clip.unconfirmed());
        let new = ui.copy();
        ui.ack(old, 5);
        ui.drain();
        assert_eq!(ui.clip.pending_update_id(), Some(new.as_str()));
        assert_eq!(ui.clip.last_confirmed_host_seq, 3);
        ui.ack(new, 4);
        ui.drain();
        assert!(!ui.clip.unconfirmed());
        assert_eq!(ui.clip.last_confirmed_host_seq, 4);

        let pending = ui.copy();
        ui.local(false);
        ui.local(true);
        ui.ack(pending, 7);
        ui.drain();
        assert!(!ui.clip.unconfirmed());
        assert_eq!(ui.clip.last_confirmed_host_seq, 4);
    }
}

#[test]
fn sync_reopened_during_a_host_pause() {
    NativeBridge::isolate_test_process();
    let mut observed = Vec::new();
    for policy in [Some(1), None] {
        let mut ui = Ui::new(policy);
        ui.queued_toggle(false);
        ui.board.count += 1; // A local copy made while off must never leave.
        ui.host(false);
        ui.drain();
        ui.queued_toggle(true);
        assert!(!ui.state.lease.permitted());
        ui.receive("host-paused", 2);
        ui.host(true);
        ui.receive("before confirmation", 3);
        // Consume the pause-period copy and the resume notice before X.
        assert!(ui.text_event(ui.events.try_recv().unwrap()).is_none());
        assert!(ui.text_event(ui.events.try_recv().unwrap()).unwrap().active);
        ui.refresh();
        assert!(ui.state.lease.permitted());
        assert_eq!(ui.clip.last_confirmed_host_seq, 1);
        assert!(ui.clip.poll(&mut ui.board).is_none());
        ui.expect(&[]);
        ui.drain();
        ui.expect(&[]);
        assert_eq!(ui.clip.last_confirmed_host_seq, 1);
        ui.receive("fresh", 3);
        ui.drain();
        let sent = ui.client.memory_sent();
        observed.push((policy, ui.board.writes, sent, ui.clip.last_confirmed_host_seq));
    }
    for (_, writes, sent, seq) in &observed {
        assert!(writes == &["fresh"] && *seq == 3 && matches!(&sent[..],
            [MessageBody::ClipboardAck(ack)] if ack.applied && ack.update_id == "fresh"
                && ack.host_seq == 3 && ack.reason.is_none()), "{observed:?}");
    }
}

#[test]
fn sync_does_not_override_control_or_a_full_queue() {
    NativeBridge::isolate_test_process();
    use deskpane_protocol::{MAX_OUTBOUND_QUEUE_LEN, Ping};
    for policy in [Some(1), None] {
        for view_only in [false, true] {
            let mut ui = Ui::new(policy);
            ui.receive("old", 2);
            ui.queued_toggle(false);
            ui.receive("disabled", 3);
            if view_only { ui.local(false); } else { ui.signal(false); }
            ui.expect(&[]);
            ui.queued_toggle(true);
            ui.receive("still-paused", 4);
            if view_only { ui.local(true); } else { ui.signal(true); }
            ui.drain();
            ui.expect(&[]);
            assert_eq!(ui.clip.last_confirmed_host_seq, 1);
            ui.receive("current", 5);
            ui.drain();
            ui.expect(&["current"]);
        }

        // Network stream startup requests control, then pause_network_input
        // reports signal_lost even before the first presented picture.
        let mut ui = Ui::reporting(policy);
        ui.client.send_batch(ui.input.set_user_control_enabled(true));
        ui.signal(false);
        ui.expect(&[]);
        ui.queued_toggle(false);
        ui.queued_toggle(true);
        ui.receive("no-picture", 1);
        ui.signal(true);
        ui.drain();
        ui.expect(&[]);
        assert_eq!(ui.clip.last_confirmed_host_seq, 0);
        ui.receive("first", 2);
        ui.drain();
        ui.expect(&["first"]);

        ui.queued_toggle(false);
        ui.host(false);
        ui.drain();
        let filler = WireMessage::v1(MessageBody::Ping(Ping { seq: 1, sent_at_ms: 0 }));
        ui.client.send_batch(vec![filler; MAX_OUTBOUND_QUEUE_LEN]);
        ui.toggle(true);
        let full = ui.client.memory_sent();
        assert_eq!(full.len(), MAX_OUTBOUND_QUEUE_LEN);
        assert!(full.iter().all(|m| matches!(m, MessageBody::Ping(_))));
        ui.host(true);
        ui.drain();
        assert!(!ui.state.lease.permitted());
        assert_eq!(ui.client.memory_sent(), [MessageBody::ControlState(ControlState {
            text_control_epoch: Some(ui.epoch),
            active: true, reason: "ready".into(),
        })]);
        ui.receive("unannounced", 3);
        ui.queued_toggle(true);
        ui.drain();
        ui.expect(&[]);
        assert_eq!(ui.clip.last_confirmed_host_seq, 2);
        ui.receive("retry", 4);
        ui.drain();
        ui.expect(&["retry"]);
    }
}

#[cfg(target_os = "macos")]
mod session;
