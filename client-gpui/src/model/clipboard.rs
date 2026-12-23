use std::collections::VecDeque;
use std::time::{Duration, Instant};

use deskpane_protocol::{
    ClipboardAck, ClipboardToggle, ClipboardUpdate, InputEvent, KeyCode, MAX_CLIPBOARD_TEXT_BYTES,
    MessageBody, WireMessage, clipboard_update_fits_frame,
};
use uuid::Uuid;

use crate::model::input::InputSessionController;

/// A lost ACK must not hold back later copies forever. Pastes give up much sooner.
const STALLED_UPDATE: Duration = Duration::from_secs(2);

#[derive(Debug, Clone)]
struct InFlightUpdate {
    update_id: String,
    change_count: i64,
    sent_at: Instant,
}

#[derive(Debug, Clone)]
struct QueuedLocalUpdate {
    update_id: String,
    change_count: i64,
    text: String,
    /// A paste waits for this copy, so a newer one may not replace it.
    paste_bound: bool,
}

/// A successful read can positively identify files or other non-text data.
/// Contention leaves the local copy unresolved until a later read succeeds.
pub enum ClipboardRead {
    Ready(Option<String>),
    Busy,
}

impl From<Option<String>> for ClipboardRead {
    fn from(text: Option<String>) -> Self {
        Self::Ready(text)
    }
}

/// Bidirectional plain-text clipboard sync state machine (matches Swift `ClipboardSyncManager`).
#[derive(Debug)]
pub struct ClipboardSyncController {
    pub local_device_id: String,
    pub enabled: bool,
    pub connected: bool,
    /// Whether this session currently holds control (false in view-only / paused state).
    pub controlling: bool,
    pub last_confirmed_host_seq: u64,
    pub last_synced_at: Option<Instant>,
    pub last_host_rejection: Option<String>,

    /// None while the latest local copy could not be read. Even with an older
    /// update in flight, the next poll or paste must retry the read.
    last_observed_change_count: Option<i64>,
    suppressed_change_count: Option<i64>,
    in_flight_update: Option<InFlightUpdate>,
    queued_local_updates: VecDeque<QueuedLocalUpdate>,
    /// Local change count whose last sync attempt was rejected or timed out, so an
    /// explicit paste retry re-sends and awaits fresh confirmation instead of pasting stale text.
    unconfirmed_change_count: Option<i64>,
    /// Why the latest local copy can never be sent. The Host still has older text,
    /// so pastes are withheld until something replaces this copy.
    local_rejection: Option<&'static str>,
    /// The user has yet to hear about `local_rejection`.
    rejection_unreported: bool,
}

impl ClipboardSyncController {
    pub fn new(local_device_id: String, initial_change_count: i64) -> Self {
        Self {
            local_device_id,
            enabled: false,
            connected: false,
            controlling: true,
            last_confirmed_host_seq: 0,
            last_synced_at: None,
            last_host_rejection: None,
            last_observed_change_count: Some(initial_change_count),
            suppressed_change_count: None,
            in_flight_update: None,
            queued_local_updates: VecDeque::new(),
            unconfirmed_change_count: None,
            local_rejection: None,
            rejection_unreported: false,
        }
    }

    pub fn is_active(&self) -> bool {
        self.connected && self.enabled && self.controlling
    }

    pub fn has_pending_ack(&self) -> bool {
        self.in_flight_update.is_some() || !self.queued_local_updates.is_empty()
    }

    /// Returns the latest local clipboard `update_id` that any newly-triggered paste must wait
    /// for (the queued newer copy if one is pending behind an in-flight write, otherwise the
    /// currently in-flight write).
    pub fn pending_ack_update_id(&self) -> Option<&str> {
        self.queued_local_updates
            .back()
            .map(|q| q.update_id.as_str())
            .or_else(|| self.in_flight_update.as_ref().map(|u| u.update_id.as_str()))
    }

    /// Returns the `update_id` currently on the wire awaiting a Host `ClipboardAck`.
    pub fn in_flight_update_id(&self) -> Option<&str> {
        self.in_flight_update
            .as_ref()
            .map(|u| u.update_id.as_str())
    }

    /// Forgets everything captured under the authorization that just ended.
    fn discard_local_updates(&mut self) {
        self.in_flight_update = None;
        self.queued_local_updates.clear();
        self.forget_unsynced_copy();
    }

    /// The local copy that could not be synchronized no longer matters, because
    /// something newer replaced it here or on the Host.
    pub fn forget_unsynced_copy(&mut self) {
        self.unconfirmed_change_count = None;
        self.local_rejection = None;
        self.rejection_unreported = false;
    }

    /// The Host clipboard is known not to hold the latest local copy.
    fn paste_would_be_stale(&self) -> bool {
        self.last_observed_change_count.is_none()
            || self.unconfirmed_change_count.is_some()
            || self.local_rejection.is_some()
    }

    fn reject_local_copy(&mut self, reason: &'static str) {
        self.local_rejection = Some(reason);
        self.rejection_unreported = true;
    }

    /// The reason to show after a copy was rejected or a paste withheld for it.
    pub fn take_rejection_notice(&mut self) -> Option<&'static str> {
        std::mem::take(&mut self.rejection_unreported)
            .then_some(self.local_rejection)
            .flatten()
    }

    /// The update a paste pressed now must wait for. A queued copy stays queued
    /// from here on, even if yet another copy follows.
    fn bind_paste(&mut self) -> Option<String> {
        if let Some(queued) = self.queued_local_updates.back_mut() {
            queued.paste_bound = true;
        }
        self.pending_ack_update_id().map(str::to_owned)
    }

    /// Gives up on the update in flight if `timed_out_update_id` is that update or
    /// waits behind it, and returns the next one to send. An unchanged clipboard is
    /// then unconfirmed, so another paste sends it again.
    pub fn on_update_timeout(&mut self, timed_out_update_id: &str) -> Option<WireMessage> {
        let known = self.in_flight_update_id() == Some(timed_out_update_id)
            || self
                .queued_local_updates
                .iter()
                .any(|q| q.update_id == timed_out_update_id);
        if !known {
            return None;
        }
        if let Some(lost) = self.in_flight_update.take() {
            self.mark_unconfirmed(lost.change_count);
        }
        self.promote_queued_update()
    }

    fn mark_unconfirmed(&mut self, change_count: i64) {
        if self.queued_local_updates.is_empty()
            && self.last_observed_change_count == Some(change_count)
        {
            self.unconfirmed_change_count = Some(change_count);
        }
    }

    /// A paste may have started just before a background write expired.
    /// Cancel only that write's strokes before advancing to the next copy.
    pub fn expire_stalled_update(
        &mut self,
        now: Instant,
        gate: &mut PasteSyncGate,
        input: &mut InputSessionController,
    ) -> Option<Settled> {
        let stalled = self
            .in_flight_update
            .as_ref()
            .filter(|u| now.saturating_duration_since(u.sent_at) >= STALLED_UPDATE)?
            .update_id
            .clone();
        let released = if gate.bound_update_id() == Some(&stalled) {
            gate.on_timeout(input)
        } else {
            Vec::new()
        };
        Some(Settled {
            input: released,
            clipboard: self.on_update_timeout(&stalled),
            restart_timer: true,
        })
    }

    pub fn set_session_connected(
        &mut self,
        connected: bool,
        initial_enabled: bool,
        current_change_count: i64,
    ) {
        self.connected = connected;
        self.enabled = initial_enabled;
        // Never dump pre-existing clipboard contents on connect.
        self.last_observed_change_count = Some(current_change_count);
        self.suppressed_change_count = None;
        self.discard_local_updates();
        self.last_host_rejection = None;
        if !connected {
            self.last_confirmed_host_seq = 0;
        }
    }

    /// Updates whether the session currently holds desktop control (false in view-only / host paused).
    /// Snapshots `current_change_count` so text copied while viewing is never dumped on takeover.
    pub fn set_controlling(&mut self, controlling: bool, current_change_count: i64) {
        if self.controlling == controlling {
            return;
        }
        self.controlling = controlling;
        self.last_observed_change_count = Some(current_change_count);
        self.suppressed_change_count = None;
        if !controlling {
            self.discard_local_updates();
        }
    }

    /// Records a local clipboard mutation made by another DeskPane feature (such as file
    /// clipboard download) so plain-text polling skips that change count cleanly.
    pub fn note_external_write(&mut self, new_change_count: i64) {
        self.suppressed_change_count = Some(new_change_count);
        self.last_observed_change_count = Some(new_change_count);
        self.forget_unsynced_copy();
    }

    pub fn set_enabled(&mut self, enabled: bool, current_change_count: i64) -> Option<WireMessage> {
        self.enabled = enabled;
        self.last_observed_change_count = Some(current_change_count);
        self.last_host_rejection = None;
        if !enabled {
            self.discard_local_updates();
        }
        if self.connected {
            Some(WireMessage::v1(MessageBody::ClipboardToggle(
                ClipboardToggle { enabled },
            )))
        } else {
            None
        }
    }

    pub fn poll_local_change<R: Into<ClipboardRead>>(
        &mut self,
        current_change_count: i64,
        read_text: impl FnOnce() -> R,
    ) -> Option<WireMessage> {
        if Some(current_change_count) == self.last_observed_change_count {
            return None;
        }
        self.observe_local_change(current_change_count, read_text)
    }

    /// Polls local clipboard right before forwarding Paste: handles both newly copied text AND
    /// retrying an unchanged local value whose previous sync was rejected or timed out.
    pub fn poll_local_change_for_paste<R: Into<ClipboardRead>>(
        &mut self,
        current_change_count: i64,
        read_text: impl FnOnce() -> R,
    ) -> Option<WireMessage> {
        if Some(current_change_count) != self.last_observed_change_count {
            return self.observe_local_change(current_change_count, read_text);
        }
        if self.is_active()
            && !self.has_pending_ack()
            && self.unconfirmed_change_count == Some(current_change_count)
        {
            return self.observe_local_change(current_change_count, read_text);
        }
        None
    }

    fn observe_local_change<R: Into<ClipboardRead>>(
        &mut self,
        current_change_count: i64,
        read_text: impl FnOnce() -> R,
    ) -> Option<WireMessage> {
        self.last_observed_change_count = Some(current_change_count);
        self.local_rejection = None;
        self.rejection_unreported = false;

        if self.suppressed_change_count == Some(current_change_count) {
            self.suppressed_change_count = None;
            self.unconfirmed_change_count = None;
            return None;
        }

        if !self.is_active() {
            return None;
        }

        // A busy clipboard can fail a reread. Only a different copy supersedes
        // the retry if we cannot build a new update.
        if self.unconfirmed_change_count != Some(current_change_count) {
            self.unconfirmed_change_count = None;
        }
        let text = match read_text().into() {
            ClipboardRead::Ready(text) => text?,
            ClipboardRead::Busy => {
                self.last_observed_change_count = None;
                return None;
            }
        };
        if text.contains('\0') {
            self.reject_local_copy("invalid_clipboard_text");
            return None;
        }

        let update = ClipboardUpdate {
            update_id: Uuid::new_v4().to_string(),
            source_device_id: self.local_device_id.clone(),
            host_seq: None,
            text,
        };
        if !clipboard_update_fits_frame(&update) {
            self.reject_local_copy("payload_too_large");
            return None;
        }

        self.unconfirmed_change_count = None;
        if self.in_flight_update.is_some() {
            // One write at a time: a newer copy must not replace the Host clipboard
            // before a paste bound to the earlier one ran. Copies nobody waits for
            // are replaced by the latest.
            if self.queued_local_updates.back().is_some_and(|q| !q.paste_bound) {
                self.queued_local_updates.pop_back();
            }
            self.queued_local_updates.push_back(QueuedLocalUpdate {
                update_id: update.update_id,
                change_count: current_change_count,
                text: update.text,
                paste_bound: false,
            });
            return None;
        }

        self.in_flight_update = Some(InFlightUpdate {
            update_id: update.update_id.clone(),
            change_count: current_change_count,
            sent_at: Instant::now(),
        });
        self.last_synced_at = Some(Instant::now());
        Some(WireMessage::v1(MessageBody::ClipboardUpdate(update)))
    }

    fn promote_queued_update(&mut self) -> Option<WireMessage> {
        if !self.is_active() || self.in_flight_update.is_some() {
            return None;
        }
        let queued = self.queued_local_updates.pop_front()?;
        let update = ClipboardUpdate {
            update_id: queued.update_id.clone(),
            source_device_id: self.local_device_id.clone(),
            host_seq: None,
            text: queued.text,
        };
        self.in_flight_update = Some(InFlightUpdate {
            update_id: queued.update_id,
            change_count: queued.change_count,
            sent_at: Instant::now(),
        });
        self.last_synced_at = Some(Instant::now());
        Some(WireMessage::v1(MessageBody::ClipboardUpdate(update)))
    }

    pub fn handle_remote_update(
        &mut self,
        update: &ClipboardUpdate,
        write_text: impl FnOnce(&str) -> i64,
    ) -> Option<WireMessage> {
        self.try_handle_remote_update(update, |text| Some(write_text(text)))
    }

    /// Applies an authoritative Host update, only advancing `last_confirmed_host_seq` and
    /// echo suppression if the OS clipboard write succeeds (`Some(new_change_count)`).
    pub fn try_handle_remote_update(
        &mut self,
        update: &ClipboardUpdate,
        write_text: impl FnOnce(&str) -> Option<i64>,
    ) -> Option<WireMessage> {
        let seq = update.host_seq.unwrap_or(0);
        let ack = if !self.enabled {
            ClipboardAck {
                update_id: update.update_id.clone(),
                host_seq: seq,
                applied: false,
                reason: Some("clipboard_sync_disabled".to_string()),
            }
        } else if !self.controlling {
            ClipboardAck {
                update_id: update.update_id.clone(),
                host_seq: seq,
                applied: false,
                reason: Some("clipboard_view_only".to_string()),
            }
        } else if update.text.len() > MAX_CLIPBOARD_TEXT_BYTES {
            ClipboardAck {
                update_id: update.update_id.clone(),
                host_seq: seq,
                applied: false,
                reason: Some("payload_too_large".to_string()),
            }
        } else if update.text.contains('\0') {
            ClipboardAck {
                update_id: update.update_id.clone(),
                host_seq: seq,
                applied: false,
                reason: Some("invalid_clipboard_text".to_string()),
            }
        } else if update.source_device_id == self.local_device_id {
            ClipboardAck {
                update_id: update.update_id.clone(),
                host_seq: seq,
                applied: false,
                reason: Some("echo_ignored".to_string()),
            }
        } else if seq > 0 && seq <= self.last_confirmed_host_seq {
            ClipboardAck {
                update_id: update.update_id.clone(),
                host_seq: self.last_confirmed_host_seq,
                applied: false,
                reason: Some("stale_sequence".to_string()),
            }
        } else if let Some(new_count) = write_text(&update.text) {
            if seq > 0 {
                self.last_confirmed_host_seq = seq;
            }
            self.suppressed_change_count = Some(new_count);
            self.last_observed_change_count = Some(new_count);
            // The update in flight still gets its ACK. Forgetting it here would let the
            // next copy reach the Host before a paste that waits for this one.
            self.queued_local_updates.clear();
            self.forget_unsynced_copy();
            self.last_synced_at = Some(Instant::now());
            self.last_host_rejection = None;
            ClipboardAck {
                update_id: update.update_id.clone(),
                host_seq: self.last_confirmed_host_seq,
                applied: true,
                reason: None,
            }
        } else {
            ClipboardAck {
                update_id: update.update_id.clone(),
                host_seq: self.last_confirmed_host_seq,
                applied: false,
                reason: Some("clipboard_write_failed".to_string()),
            }
        };

        if self.connected && ack.applied {
            Some(WireMessage::v1(MessageBody::ClipboardAck(ack)))
        } else {
            None
        }
    }

    /// Processes a Host `ClipboardAck`. Returns `true` when this ACK resolves the currently
    /// in-flight local update. Call `handle_host_ack_and_next` when the caller can immediately
    /// transmit the next serialized local update after flushing any bound paste shortcut.
    pub fn handle_host_ack(&mut self, ack: &ClipboardAck) -> bool {
        self.handle_host_ack_and_next(ack).0
    }

    /// Processes a Host `ClipboardAck`, returning `(resolved_in_flight, next_serialized_update)`.
    /// Only clears `in_flight_update` on an exact `update_id` match; marks rejected updates as
    /// unconfirmed so unchanged paste retries re-send and await positive confirmation.
    pub fn handle_host_ack_and_next(&mut self, ack: &ClipboardAck) -> (bool, Option<WireMessage>) {
        if ack.host_seq > self.last_confirmed_host_seq {
            self.last_confirmed_host_seq = ack.host_seq;
        }
        let resolved = self
            .in_flight_update
            .as_ref()
            .is_some_and(|u| u.update_id == ack.update_id);
        if !resolved {
            if !ack.applied {
                self.last_host_rejection = ack.reason.clone();
            }
            return (false, None);
        }
        let settled = self.in_flight_update.take().unwrap();
        if ack.applied {
            self.last_host_rejection = None;
            if self.unconfirmed_change_count == Some(settled.change_count) {
                self.unconfirmed_change_count = None;
            }
            self.last_synced_at = Some(Instant::now());
        } else {
            self.last_host_rejection = ack.reason.clone();
            self.mark_unconfirmed(settled.change_count);
        }
        let next = self.promote_queued_update();
        (true, next)
    }
}

/// Outcome of routing a key event through `PasteSyncGate`.
#[derive(Debug, PartialEq)]
pub enum PasteKeyDecision {
    /// No paste barrier active; transmit `msgs` immediately.
    SendNow(Vec<WireMessage>),
    /// A new paste barrier was just armed; caller should start its bounded timeout.
    Armed,
    /// Barrier was already active; `msgs` were buffered in sequence order.
    Deferred,
}

#[derive(Debug)]
struct QueuedInput {
    msg: WireMessage,
    /// The update a paste key event waits for. Everything else, also a modifier
    /// synthesized for the paste, is `None` and is sent whatever happens to it.
    paste_bound_to: Option<String>,
}

/// A paste key that is still down.
#[derive(Debug)]
struct PasteStroke {
    key: KeyCode,
    update_id: String,
}

/// Holds back sequenced input, keyboard and pointer alike, while a paste waits for
/// the Host to confirm the clipboard it is meant for.
///
/// All of it stays in one queue in the order it was numbered, because the Host drops
/// input that arrives behind a later number. Cancelling a paste removes the events of
/// the paste key only. Modifiers and buttons keep their presses and releases, so none
/// gets stuck and shortcuts typed after the paste keep their meaning.
#[derive(Debug, Default)]
pub struct PasteSyncGate {
    awaited_updates: VecDeque<String>,
    queue: VecDeque<QueuedInput>,
    strokes: Vec<PasteStroke>,
}

fn key_event(msg: &WireMessage) -> Option<(KeyCode, bool)> {
    match &msg.body {
        MessageBody::InputEvent(ev) => match ev.event {
            InputEvent::Key { key, repeat, .. } => Some((key, repeat)),
            _ => None,
        },
        _ => None,
    }
}

fn is_mouse_move(msg: &WireMessage) -> bool {
    matches!(&msg.body, MessageBody::InputEvent(ev) if matches!(ev.event, InputEvent::MouseMoveAbs { .. }))
}

impl PasteSyncGate {
    pub fn is_active(&self) -> bool {
        !self.awaited_updates.is_empty()
    }

    /// The update that the first waiting paste needs.
    pub fn bound_update_id(&self) -> Option<&str> {
        self.awaited_updates.front().map(String::as_str)
    }

    /// Routes a keyboard event emitted by `InputSessionController::handle_key`.
    pub fn on_key(
        &mut self,
        key: KeyCode,
        pressed: bool,
        msgs: Vec<WireMessage>,
        is_paste: bool,
        pending_clipboard_update_id: Option<&str>,
    ) -> PasteKeyDecision {
        if msgs.is_empty() {
            return PasteKeyDecision::SendNow(msgs);
        }
        let was_active = self.is_active();
        // Without a pending update a paste still belongs behind the ones that wait.
        let target = (is_paste && pressed)
            .then(|| {
                pending_clipboard_update_id
                    .map(str::to_owned)
                    .or_else(|| self.awaited_updates.back().cloned())
            })
            .flatten();
        if !was_active && target.is_none() {
            return PasteKeyDecision::SendNow(msgs);
        }

        let repeat = msgs.iter().any(|m| key_event(m) == Some((key, true)));
        let bound = if let Some(update_id) = target {
            if !self.awaited_updates.contains(&update_id) {
                self.awaited_updates.push_back(update_id.clone());
            }
            self.strokes.retain(|s| s.key != key);
            self.strokes.push(PasteStroke { key, update_id: update_id.clone() });
            Some(update_id)
        } else {
            let stroke = self.strokes.iter().position(|s| s.key == key);
            match stroke {
                Some(i) if pressed && repeat => Some(self.strokes[i].update_id.clone()),
                Some(i) => {
                    let ended = self.strokes.remove(i);
                    // A new press without a release in between is a stroke of its own.
                    (!pressed).then_some(ended.update_id)
                }
                None => None,
            }
        };
        for msg in msgs {
            let paste_bound_to = bound
                .clone()
                .filter(|_| key_event(&msg).is_some_and(|(k, _)| k == key));
            self.queue.push_back(QueuedInput { msg, paste_bound_to });
        }
        if was_active { PasteKeyDecision::Deferred } else { PasteKeyDecision::Armed }
    }

    /// Routes any sequenced input that does not come from the keyboard.
    pub fn on_sequenced_input(&mut self, msgs: Vec<WireMessage>) -> Vec<WireMessage> {
        if !self.is_active() {
            return msgs;
        }
        for msg in msgs {
            if is_mouse_move(&msg)
                && let Some(last) = self.queue.back_mut()
                && is_mouse_move(&last.msg)
            {
                last.msg = msg;
                continue;
            }
            self.queue.push_back(QueuedInput { msg, paste_bound_to: None });
        }
        Vec::new()
    }

    /// Only the ACK of the first awaited update settles anything. A rejection cancels
    /// the pastes that waited for it.
    pub fn on_clipboard_ack(
        &mut self,
        ack: &ClipboardAck,
        input: &mut InputSessionController,
    ) -> Vec<WireMessage> {
        if self.bound_update_id() != Some(ack.update_id.as_str()) {
            return Vec::new();
        }
        self.settle_head(ack.applied, input)
    }

    /// Cancels the pastes that wait for the first awaited update.
    pub fn on_timeout(&mut self, input: &mut InputSessionController) -> Vec<WireMessage> {
        self.settle_head(false, input)
    }

    /// Cancels every waiting paste and returns the other input, such as when the user
    /// turns clipboard sync off.
    pub fn cancel_all(&mut self, input: &mut InputSessionController) -> Vec<WireMessage> {
        for stroke in self.strokes.drain(..) {
            input.forget_key(stroke.key);
        }
        self.awaited_updates.clear();
        self.queue
            .drain(..)
            .filter(|e| e.paste_bound_to.is_none())
            .map(|e| e.msg)
            .collect()
    }

    /// Discards all deferred input. Only for boundaries that also send
    /// `ReleaseAllInput` or end the session: releases are discarded too.
    pub fn invalidate(&mut self) {
        self.awaited_updates.clear();
        self.queue.clear();
        self.strokes.clear();
    }

    fn settle_head(&mut self, applied: bool, input: &mut InputSessionController) -> Vec<WireMessage> {
        let Some(head) = self.awaited_updates.pop_front() else {
            return Vec::new();
        };
        self.strokes.retain(|s| {
            let settled = s.update_id == head;
            if settled && !applied {
                // The Host never saw this press, so its repeats must not follow.
                input.forget_key(s.key);
            }
            !settled
        });
        // Input behind the next waiting paste keeps waiting with it.
        let end = self
            .queue
            .iter()
            .position(|e| e.paste_bound_to.as_ref().is_some_and(|id| self.awaited_updates.contains(id)))
            .unwrap_or(self.queue.len());
        self.queue
            .drain(..end)
            .filter(|e| applied || e.paste_bound_to.as_ref() != Some(&head))
            .map(|e| e.msg)
            .collect()
    }
}

/// What a key event leads to. `clipboard` is sent before anything in `decision`.
#[derive(Debug)]
pub struct RoutedKey {
    pub clipboard: Option<WireMessage>,
    pub decision: PasteKeyDecision,
}

/// Takes a local key event to the gate. A paste first offers the current clipboard
/// and is then bound to the update that carries it.
pub fn route_key<R: Into<ClipboardRead>>(
    clipboard: &mut ClipboardSyncController,
    gate: &mut PasteSyncGate,
    input: &mut InputSessionController,
    (key, pressed, is_repeat): (KeyCode, bool, bool),
    change_count: impl FnOnce() -> i64,
    read_text: impl FnOnce() -> R,
) -> RoutedKey {
    let (mut msgs, is_paste) = input.handle_key(key, pressed, is_repeat);
    let mut update = None;
    let mut pending = None;
    if is_paste && clipboard.is_active() {
        update = clipboard.poll_local_change_for_paste(change_count(), read_text);
        if clipboard.paste_would_be_stale() {
            clipboard.rejection_unreported = clipboard.local_rejection.is_some();
            // Cancel this stroke and its repeats before binding to any older
            // write. Keep synthesized modifiers in sequence.
            input.forget_key(key);
            msgs.retain(|m| !matches!(key_event(m), Some((k, _)) if k == key));
            return RoutedKey {
                clipboard: None,
                decision: PasteKeyDecision::SendNow(gate.on_sequenced_input(msgs)),
            };
        }
        pending = clipboard.bind_paste();
    }
    RoutedKey {
        clipboard: update,
        decision: gate.on_key(key, pressed, msgs, is_paste, pending.as_deref()),
    }
}

/// What to send once an update is confirmed, rejected or given up on: `input` first,
/// so that a paste runs before the next copy replaces the clipboard.
#[derive(Debug)]
pub struct Settled {
    pub input: Vec<WireMessage>,
    pub clipboard: Option<WireMessage>,
    /// The first waiting paste is another one, or its update was only sent now.
    pub restart_timer: bool,
}

pub fn settle_ack(
    clipboard: &mut ClipboardSyncController,
    gate: &mut PasteSyncGate,
    input: &mut InputSessionController,
    ack: &ClipboardAck,
) -> Settled {
    if clipboard.in_flight_update_id() != Some(ack.update_id.as_str()) {
        return Settled { input: Vec::new(), clipboard: None, restart_timer: false };
    }
    let head = gate.bound_update_id() == Some(ack.update_id.as_str());
    let released = gate.on_clipboard_ack(ack, input);
    let (_, next) = clipboard.handle_host_ack_and_next(ack);
    Settled { input: released, restart_timer: head || next.is_some(), clipboard: next }
}

pub fn settle_timeout(
    clipboard: &mut ClipboardSyncController,
    gate: &mut PasteSyncGate,
    input: &mut InputSessionController,
) -> Settled {
    let head = gate.bound_update_id().map(str::to_owned);
    let released = gate.on_timeout(input);
    let next = head.and_then(|id| clipboard.on_update_timeout(&id));
    Settled { input: released, restart_timer: true, clipboard: next }
}
