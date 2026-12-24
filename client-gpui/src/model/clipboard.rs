use std::time::Instant;

use deskpane_protocol::{
    ClipboardAck, ClipboardToggle, ClipboardUpdate, MAX_CLIPBOARD_TEXT_BYTES, MessageBody,
    WireMessage, framing::encode_frame,
};
use uuid::Uuid;

use super::paste::{PasteGate, Undelivered};
use crate::bridge::{ClipboardAccess, ClipboardText};

/// The parts of the bridge that desktop sync reads, so that tests can stand in
/// for the user's clipboard.
pub trait LocalClipboard {
    fn pending(&mut self) -> Option<i64>;
    fn change_count(&mut self) -> i64;
    fn read_text(&mut self) -> ClipboardText;
}

/// A clipboard that stays unreadable for so many looks in a row, five seconds
/// of polling, is given up until the next copy.
const MAX_LOOKS: u32 = 25;

/// Tracks the session's right to use the local clipboard.
///
/// Slow work, such as converting an image, keeps the `generation` it started
/// with. The result counts only while that generation still holds. Losing
/// focus keeps it. Any loss of permission ends it for good, also when
/// permission returns before the work is done.
#[derive(Debug, Default)]
pub struct ClipboardLease {
    access: ClipboardAccess,
    generation: u64,
}

impl ClipboardLease {
    /// Returns the new access if the platform must hear about it.
    pub fn update(&mut self, permitted: bool, focused: bool) -> Option<ClipboardAccess> {
        let next = match (permitted, focused) {
            (false, _) => ClipboardAccess::Off,
            (true, true) => ClipboardAccess::Active,
            (true, false) => ClipboardAccess::Paused,
        };
        if next == self.access {
            return None;
        }
        if next == ClipboardAccess::Off {
            self.generation += 1;
        }
        self.access = next;
        Some(next)
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn permitted(&self) -> bool {
        self.access != ClipboardAccess::Off
    }

    pub fn holds(&self, generation: u64) -> bool {
        self.permitted() && generation == self.generation
    }
}

/// The copied text was not sent, because it does not fit in one message.
#[derive(Debug, PartialEq, Eq)]
pub struct TextTooLarge;

/// Bidirectional plain-text clipboard sync state machine (matches Swift `ClipboardSyncManager`).
#[derive(Debug)]
pub struct ClipboardSyncController {
    pub local_device_id: String,
    pub enabled: bool,
    pub connected: bool,
    pub last_confirmed_host_seq: u64,
    pub last_synced_at: Option<Instant>,

    last_observed_change_count: i64,
    suppressed_change_count: Option<i64>,
    pending_ack_update_id: Option<String>,
    pub paste: PasteGate,
    /// The copy that cannot be read yet, and how often we looked.
    busy: Option<(i64, u32)>,
}

impl ClipboardSyncController {
    pub fn new(local_device_id: String, initial_change_count: i64) -> Self {
        Self {
            local_device_id,
            enabled: false,
            connected: false,
            last_confirmed_host_seq: 0,
            last_synced_at: None,
            last_observed_change_count: initial_change_count,
            suppressed_change_count: None,
            pending_ack_update_id: None,
            paste: PasteGate::default(),
            busy: None,
        }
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
        self.last_observed_change_count = current_change_count;
        self.suppressed_change_count = None;
        self.pending_ack_update_id = None;
        self.paste.settle();
        if !connected {
            self.last_confirmed_host_seq = 0;
        }
    }

    /// Whatever is on the clipboard now is old news.
    pub fn rebaseline(&mut self, current_change_count: i64) {
        if self.paste.is_unread() {
            self.paste.refused(Undelivered::Failed);
        }
        self.last_observed_change_count = current_change_count;
        self.suppressed_change_count = None;
    }

    /// The Host has not answered yet.
    #[cfg(all(test, target_os = "macos"))]
    pub fn unconfirmed(&self) -> bool {
        self.pending_ack_update_id.is_some()
    }

    /// Text that had not left yet was taken back along with the permission.
    pub fn withdrawn(&mut self) {
        self.pending_ack_update_id = None;
        self.paste.refused(Undelivered::Failed);
    }

    pub fn set_enabled(&mut self, enabled: bool, current_change_count: i64) -> Option<WireMessage> {
        self.enabled = enabled;
        self.paste.settle();
        self.last_observed_change_count = current_change_count;
        if !enabled {
            self.pending_ack_update_id = None;
        }
        if self.connected {
            Some(WireMessage::v1(MessageBody::ClipboardToggle(
                ClipboardToggle { enabled },
            )))
        } else {
            None
        }
    }

    /// Looks for text that the user copied since the last time.
    pub fn poll(&mut self, local: &mut dyn LocalClipboard) -> Option<Result<WireMessage, TextTooLarge>> {
        // In this order, so that a copy completed in between is not missed.
        let pending = local.pending();
        let count = local.change_count();
        self.note_pending(pending, count);
        self.poll_local_change(count, || local.read_text())
    }

    /// Call with `clipboard_pending` before every `poll_local_change`. The
    /// change count alone would hide a copy that is still being read.
    pub fn note_pending(&mut self, pending: Option<i64>, current_change_count: i64) {
        if !self.connected || !self.enabled {
            return;
        }
        match pending {
            Some(count) if count != self.last_observed_change_count => {
                if self.keep_looking(count) {
                    self.paste.unread(count);
                } else if self.paste.is_unread() {
                    self.paste.refused(Undelivered::Failed);
                }
            }
            // The platform gave up on it.
            None if current_change_count == self.last_observed_change_count
                && self.paste.is_unread() =>
            {
                self.paste.refused(Undelivered::Failed);
            }
            _ => {}
        }
    }

    fn keep_looking(&mut self, count: i64) -> bool {
        let looks = self.busy.filter(|(busy, _)| *busy == count).map_or(0, |(_, looks)| looks);
        self.busy = Some((count, looks.saturating_add(1)));
        looks < MAX_LOOKS
    }

    pub fn poll_local_change(
        &mut self,
        current_change_count: i64,
        read_text: impl FnOnce() -> ClipboardText,
    ) -> Option<Result<WireMessage, TextTooLarge>> {
        if current_change_count == self.last_observed_change_count {
            return None;
        }
        let before = self.last_observed_change_count;
        self.last_observed_change_count = current_change_count;

        if self.suppressed_change_count == Some(current_change_count) {
            self.suppressed_change_count = None;
            return None;
        }

        if !self.connected || !self.enabled {
            return None;
        }

        let text = match read_text() {
            ClipboardText::Busy if self.keep_looking(current_change_count) => {
                self.last_observed_change_count = before;
                self.paste.unread(current_change_count);
                return None;
            }
            other => other,
        };
        let text = match text {
            // Clipboards that end text with NUL would keep only a part of it.
            ClipboardText::Text(text) if text.contains('\0') => {
                self.paste.refused(Undelivered::Failed);
                return None;
            }
            ClipboardText::Text(text) => text,
            ClipboardText::TooLarge => {
                self.paste.refused(Undelivered::TooLarge);
                return Some(Err(TextTooLarge));
            }
            ClipboardText::Busy => {
                self.paste.refused(Undelivered::Failed);
                return None;
            }
            ClipboardText::None => {
                self.paste.nothing_to_send(self.pending_ack_update_id.clone());
                return None;
            }
        };
        let update_id = Uuid::new_v4().to_string();
        let update = ClipboardUpdate {
            update_id: update_id.clone(),
            source_device_id: self.local_device_id.clone(),
            host_seq: None,
            text,
        };
        let message = WireMessage::v1(MessageBody::ClipboardUpdate(update));
        // Escaping can make the message much longer than the text. A frame
        // that is too long would end the session, so encode it to find out.
        // An earlier update may still be waiting for its confirmation.
        if encode_frame(&message).is_err() {
            self.paste.refused(Undelivered::TooLarge);
            return Some(Err(TextTooLarge));
        }
        self.paste.sending(current_change_count, update_id.clone());
        self.pending_ack_update_id = Some(update_id);
        Some(Ok(message))
    }

    /// `write_text` returns the new change count, or nothing if it failed. A
    /// failed write is never confirmed and leaves the baseline alone.
    pub fn handle_remote_update(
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
        } else if update.text.len() > MAX_CLIPBOARD_TEXT_BYTES {
            ClipboardAck {
                update_id: update.update_id.clone(),
                host_seq: seq,
                applied: false,
                reason: Some("payload_too_large".to_string()),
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
        } else {
            // See `poll_local_change` about NUL.
            let new_count = (!update.text.contains('\0')).then(|| write_text(&update.text))??;
            if seq > 0 {
                self.last_confirmed_host_seq = seq;
            }
            self.suppressed_change_count = Some(new_count);
            self.last_observed_change_count = new_count;
            // An update of ours that is still on its way may replace this
            // text on the Host again.
            if self.pending_ack_update_id.is_none() {
                self.paste.settle();
            }
            self.last_synced_at = Some(Instant::now());
            ClipboardAck {
                update_id: update.update_id.clone(),
                host_seq: self.last_confirmed_host_seq,
                applied: true,
                reason: None,
            }
        };

        if self.connected && ack.applied {
            Some(WireMessage::v1(MessageBody::ClipboardAck(ack)))
        } else {
            None
        }
    }

    pub fn handle_host_ack(&mut self, ack: &ClipboardAck) {
        if ack.reason.as_deref() == Some("clipboard_sync_disabled") {
            self.paste.sync_disabled(&ack.update_id);
        } else {
            self.paste.answered(&ack.update_id, ack.applied);
        }
        if ack.host_seq > self.last_confirmed_host_seq {
            self.last_confirmed_host_seq = ack.host_seq;
        }
        if self.pending_ack_update_id.as_deref() == Some(ack.update_id.as_str()) {
            self.pending_ack_update_id = None;
            if ack.applied {
                self.last_synced_at = Some(Instant::now());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::paste::Paste;
    use ClipboardAccess::*;

    #[test]
    fn permission_lost_and_regained_while_unfocused_starts_over() {
        let mut lease = ClipboardLease::default();
        assert_eq!(lease.update(false, true), None);
        assert_eq!(lease.update(true, true), Some(Active));
        let started = lease.generation();
        assert_eq!(lease.update(true, false), Some(Paused));
        assert!(lease.holds(started), "losing focus alone keeps the work");
        // The platform must see both steps, or it would report the copy made
        // while access was withdrawn.
        assert_eq!(lease.update(false, false), Some(Off));
        assert!(!lease.holds(started) && !lease.holds(lease.generation()));
        assert_eq!(lease.update(true, false), Some(Paused));
        assert_eq!(lease.update(true, true), Some(Active));
        assert_eq!(lease.update(true, true), None);
        assert!(!lease.holds(started), "late work must not land in a new session");
        assert!(lease.holds(lease.generation()));
    }

    #[test]
    fn a_copy_syncs_after_losing_focus_but_not_after_losing_permission() {
        let mut lease = ClipboardLease::default();
        let mut clip = ClipboardSyncController::new("client".into(), 0);
        clip.set_session_connected(true, true, 0);
        let mut enter = |clip: &mut ClipboardSyncController, permitted, focused, count| {
            let before = lease.permitted();
            if lease.update(permitted, focused).is_some() && !before {
                clip.rebaseline(count);
            }
        };
        enter(&mut clip, true, true, 0);
        enter(&mut clip, true, false, 1);
        enter(&mut clip, true, true, 1);
        assert!(clip.poll_local_change(1, || ClipboardText::Text("from another window".into())).is_some());
        enter(&mut clip, false, true, 1);
        enter(&mut clip, true, true, 2);
        assert!(clip.poll_local_change(2, || panic!("read a private copy")).is_none());
        assert!(clip.poll_local_change(3, || ClipboardText::Text("new".into())).is_some());
    }

    #[test]
    fn only_a_confirmed_write_counts_as_synced() {
        let mut clip = ClipboardSyncController::new("client".into(), 0);
        clip.set_session_connected(true, true, 0);
        for applied in [false, true] {
            let sent = clip.poll_local_change(i64::from(applied) + 1, || ClipboardText::Text("text".into()));
            let Some(Ok(MessageBody::ClipboardUpdate(sent))) = sent.map(|r| r.map(|m| m.body)) else { panic!() };
            assert!(clip.last_synced_at.is_none());
            clip.handle_host_ack(&ClipboardAck {
                update_id: sent.update_id,
                host_seq: 1,
                applied,
                reason: None,
            });
            assert_eq!(clip.last_synced_at.is_some(), applied);
        }
    }

    fn remote(seq: u64) -> ClipboardUpdate {
        ClipboardUpdate {
            update_id: format!("host-{seq}"),
            source_device_id: "host".into(),
            host_seq: Some(seq),
            text: "remote".into(),
        }
    }

    fn connected() -> ClipboardSyncController {
        let mut clip = ClipboardSyncController::new("client".into(), 0);
        clip.set_session_connected(true, true, 0);
        clip
    }

    /// Copies text and returns the id under which it was sent.
    fn copy(clip: &mut ClipboardSyncController, count: i64) -> String {
        match clip.poll_local_change(count, || ClipboardText::Text("local".into())) {
            Some(Ok(WireMessage { body: MessageBody::ClipboardUpdate(sent), .. })) => sent.update_id,
            other => panic!("{other:?}"),
        }
    }

    fn answer(clip: &mut ClipboardSyncController, update_id: String, applied: bool) {
        clip.handle_host_ack(&ClipboardAck { update_id, host_seq: 1, applied, reason: None });
    }

    #[test]
    fn a_paste_waits_for_the_confirmation_of_its_own_copy() {
        let mut clip = connected();
        assert_eq!(clip.paste.paste(0), Paste::Now, "nothing was copied here");
        let old = copy(&mut clip, 1);
        let new = copy(&mut clip, 2);
        assert_eq!(clip.paste.paste(0), Paste::Wait);
        answer(&mut clip, old, true);
        assert_eq!(clip.paste.paste(0), Paste::Wait, "the answer is about an older copy");
        answer(&mut clip, new, true);
        assert_eq!(clip.paste.outcome(), Some(Paste::Now));

        // A copy made while the paste waits must not be pasted instead.
        let first = copy(&mut clip, 3);
        assert_eq!(clip.paste.paste(0), Paste::Wait);
        let second = copy(&mut clip, 4);
        for id in [first, second] {
            answer(&mut clip, id, true);
            assert_eq!(clip.paste.outcome(), None);
        }
        assert_eq!(clip.paste.paste(0), Paste::Now);
    }

    #[test]
    fn a_copy_that_was_not_delivered_keeps_older_text_from_being_pasted() {
        let oversize = [
            // Refused by the platform, by length, and once it is encoded.
            ClipboardText::TooLarge,
            ClipboardText::Text("x".repeat(MAX_CLIPBOARD_TEXT_BYTES + 1)),
            ClipboardText::Text("\u{1}".repeat(MAX_CLIPBOARD_TEXT_BYTES / 2)),
        ];
        let refused = Paste::Refuse(Undelivered::TooLarge);
        for text in oversize {
            let mut clip = connected();
            let old = copy(&mut clip, 1);
            assert_eq!(clip.poll_local_change(2, || text.clone()), Some(Err(TextTooLarge)));
            assert_eq!(clip.paste.paste(0), refused);
            // Neither pasting again nor a late answer helps.
            assert!(clip.poll_local_change(2, || panic!("unchanged")).is_none());
            assert_eq!(clip.paste.paste(0), refused);
            // The Host sent this before the older copy replaced it there.
            assert!(clip.handle_remote_update(&remote(1), |_| Some(4)).is_some());
            assert_eq!(clip.paste.paste(0), refused);
            answer(&mut clip, old, true);
            assert_eq!(clip.paste.paste(0), refused);
            // A failed write leaves the refused copy here.
            assert!(clip.handle_remote_update(&remote(3), |_| None).is_none());
            assert_eq!(clip.paste.paste(0), refused);
            assert!(clip.handle_remote_update(&remote(3), |_| Some(5)).is_some());
            assert_eq!(clip.paste.outcome(), None, "a refused paste does not come back");
            assert_eq!(clip.paste.paste(0), Paste::Now, "copied and pasted on the Host");

            assert_eq!(clip.poll_local_change(6, || text.clone()), Some(Err(TextTooLarge)));
            let short = copy(&mut clip, 7);
            assert_eq!(clip.paste.paste(0), Paste::Wait);
            answer(&mut clip, short, false);
            assert_eq!(clip.paste.outcome(), Some(Paste::Refuse(Undelivered::Failed)));
            clip.set_enabled(false, 7);
            assert_eq!(clip.paste.paste(0), Paste::Now, "the remote clipboard stands alone");

            // Files copied later replace the refused text. The Host gets the
            // text before that first.
            clip.set_enabled(true, 7);
            let old = copy(&mut clip, 8);
            assert_eq!(clip.poll_local_change(9, || text.clone()), Some(Err(TextTooLarge)));
            assert!(clip.poll_local_change(10, || ClipboardText::None).is_none());
            assert_eq!(clip.paste.paste(0), Paste::Wait);
            answer(&mut clip, old, true);
            assert_eq!(clip.paste.paste(0), Paste::Now);
        }
    }

    #[test]
    fn a_busy_clipboard_is_read_again_and_given_up_in_the_end() {
        let mut clip = connected();
        assert!(clip.poll_local_change(1, || ClipboardText::Busy).is_none());
        assert_eq!(clip.paste.paste(0), Paste::Wait);
        let id = copy(&mut clip, 1);
        assert_eq!(clip.paste.outcome(), Some(Paste::Wait), "still the same copy");
        answer(&mut clip, id, true);
        assert_eq!(clip.paste.outcome(), Some(Paste::Now));

        assert!(clip.poll_local_change(2, || ClipboardText::Busy).is_none());
        assert_eq!(clip.paste.paste(0), Paste::Wait);
        copy(&mut clip, 3);
        assert_eq!(clip.paste.outcome(), None, "another copy");

        for _ in 0..=MAX_LOOKS {
            assert!(clip.poll_local_change(4, || ClipboardText::Busy).is_none());
        }
        assert_eq!(clip.paste.paste(0), Paste::Refuse(Undelivered::Failed));
        assert!(clip.poll_local_change(4, || panic!("given up")).is_none());
        copy(&mut clip, 5);
    }

    #[test]
    fn an_unchanged_count_does_not_hide_a_copy_that_is_still_being_read() {
        let start = || {
            let mut clip = connected();
            let id = copy(&mut clip, 1);
            answer(&mut clip, id, true);
            // Nothing new: pasting works as always.
            clip.note_pending(None, 1);
            assert!(clip.poll_local_change(1, || panic!("unchanged")).is_none());
            assert_eq!(clip.paste.paste(0), Paste::Now);
            // A new selection, of which the platform only knows that it exists.
            clip.note_pending(Some(2), 1);
            assert!(clip.poll_local_change(1, || panic!("unchanged")).is_none());
            assert_eq!(clip.paste.paste(0), Paste::Wait);
            clip
        };
        // It arrives, and then on the Host.
        let mut clip = start();
        clip.note_pending(None, 2);
        let id = copy(&mut clip, 2);
        assert_eq!(clip.paste.outcome(), Some(Paste::Wait));
        answer(&mut clip, id, true);
        assert_eq!(clip.paste.outcome(), Some(Paste::Now));
        // The Host refuses it, or it is too large.
        let mut clip = start();
        let id = copy(&mut clip, 2);
        answer(&mut clip, id, false);
        assert_eq!(clip.paste.outcome(), Some(Paste::Refuse(Undelivered::Failed)));
        let mut clip = start();
        assert!(clip.poll_local_change(2, || ClipboardText::TooLarge).is_some());
        assert_eq!(clip.paste.outcome(), Some(Paste::Refuse(Undelivered::TooLarge)));
        // Yet another copy takes its place.
        let mut clip = start();
        clip.note_pending(Some(3), 1);
        assert_eq!(clip.paste.outcome(), None);
        let id = copy(&mut clip, 3);
        answer(&mut clip, id, true);
        assert_eq!(clip.paste.outcome(), None);
        // Nothing comes of it, or it takes too long.
        let mut clip = start();
        clip.note_pending(None, 1);
        assert_eq!(clip.paste.outcome(), Some(Paste::Refuse(Undelivered::Failed)));
        let mut clip = start();
        for _ in 0..MAX_LOOKS + 5 {
            clip.note_pending(Some(2), 1);
        }
        assert_eq!(clip.paste.paste(0), Paste::Refuse(Undelivered::Failed));
        // It can still be sent when it arrives late, but the old paste is over.
        let id = copy(&mut clip, 2);
        assert_eq!(clip.paste.outcome(), None);
        answer(&mut clip, id, true);
        assert_eq!(clip.paste.paste(0), Paste::Now);
        // Permission is withdrawn and given again.
        let mut clip = start();
        clip.rebaseline(1);
        assert_eq!(clip.paste.paste(0), Paste::Refuse(Undelivered::Failed));
    }

    #[test]
    fn a_host_without_sync_keeps_its_own_clipboard_usable() {
        let mut clip = connected();
        let id = copy(&mut clip, 1);
        clip.handle_host_ack(&ClipboardAck {
            update_id: id,
            host_seq: 0,
            applied: false,
            reason: Some("clipboard_sync_disabled".into()),
        });
        assert_eq!(clip.paste.paste(0), Paste::Now);
    }
}
