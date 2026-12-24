use std::time::Instant;

use deskpane_protocol::{
    ClipboardAck, ClipboardToggle, ClipboardUpdate, MAX_CLIPBOARD_TEXT_BYTES, MessageBody,
    WireMessage, framing::encode_frame,
};
use uuid::Uuid;

use crate::bridge::ClipboardAccess;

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

/// The copied text does not fit in one message, so it was not sent.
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
    /// The latest local text was refused, so the Host still has an older one.
    refused: bool,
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
            refused: false,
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
        self.refused = false;
        if !connected {
            self.last_confirmed_host_seq = 0;
        }
    }

    /// Whatever is on the clipboard now is old news.
    pub fn rebaseline(&mut self, current_change_count: i64) {
        self.last_observed_change_count = current_change_count;
        self.suppressed_change_count = None;
    }

    pub fn set_enabled(&mut self, enabled: bool, current_change_count: i64) -> Option<WireMessage> {
        self.enabled = enabled;
        self.refused = false;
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

    /// Pasting now would insert older text than the user copied. Only a newer
    /// text ends this: one that was sent, or one that came from the Host.
    /// Confirmations and copied files say nothing about the text there.
    pub fn paste_blocked(&self) -> bool {
        self.refused
    }

    pub fn poll_local_change(
        &mut self,
        current_change_count: i64,
        read_text: impl FnOnce() -> Option<String>,
    ) -> Option<Result<WireMessage, TextTooLarge>> {
        if current_change_count == self.last_observed_change_count {
            return None;
        }
        self.last_observed_change_count = current_change_count;

        if self.suppressed_change_count == Some(current_change_count) {
            self.suppressed_change_count = None;
            return None;
        }

        if !self.connected || !self.enabled {
            return None;
        }

        let text = read_text()?;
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
        self.refused = encode_frame(&message).is_err();
        if self.refused {
            return Some(Err(TextTooLarge));
        }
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
            let new_count = write_text(&update.text)?;
            if seq > 0 {
                self.last_confirmed_host_seq = seq;
            }
            self.suppressed_change_count = Some(new_count);
            self.last_observed_change_count = new_count;
            // An update of ours that is still on its way may replace this
            // text on the Host again.
            if self.pending_ack_update_id.is_none() {
                self.refused = false;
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
        assert!(clip.poll_local_change(1, || Some("from another window".into())).is_some());
        enter(&mut clip, false, true, 1);
        enter(&mut clip, true, true, 2);
        assert!(clip.poll_local_change(2, || panic!("read a private copy")).is_none());
        assert!(clip.poll_local_change(3, || Some("new".into())).is_some());
    }

    #[test]
    fn only_a_confirmed_write_counts_as_synced() {
        let mut clip = ClipboardSyncController::new("client".into(), 0);
        clip.set_session_connected(true, true, 0);
        for applied in [false, true] {
            let sent = clip.poll_local_change(i64::from(applied) + 1, || Some("text".into()));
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

    #[test]
    fn pasting_stays_blocked_until_the_host_has_newer_text() {
        let huge = || Some("x".repeat(MAX_CLIPBOARD_TEXT_BYTES + 1));
        let from_host = |seq| ClipboardUpdate {
            update_id: format!("host-{seq}"),
            source_device_id: "host".into(),
            host_seq: Some(seq),
            text: "remote".into(),
        };
        let mut clip = ClipboardSyncController::new("client".into(), 0);
        clip.set_session_connected(true, true, 0);
        let Some(Ok(old)) = clip.poll_local_change(1, || Some("old".into())) else { panic!() };
        let MessageBody::ClipboardUpdate(old) = old.body else { panic!() };
        assert_eq!(clip.poll_local_change(2, huge), Some(Err(TextTooLarge)));
        // Pasting again looks again and finds nothing new. Files have no text.
        assert!(clip.poll_local_change(2, || panic!("unchanged")).is_none());
        assert!(clip.poll_local_change(3, || None).is_none());
        assert!(clip.paste_blocked());
        // The Host sent this before "old" replaced it there.
        assert!(clip.handle_remote_update(&from_host(1), |_| Some(4)).is_some());
        assert!(clip.paste_blocked());
        clip.handle_host_ack(&ClipboardAck {
            update_id: old.update_id,
            host_seq: 2,
            applied: true,
            reason: None,
        });
        assert!(clip.paste_blocked(), "a late confirmation is about older text");
        // A write that failed here leaves the refused copy in place.
        assert!(clip.handle_remote_update(&from_host(3), |_| None).is_none());
        assert!(clip.paste_blocked());
        assert!(clip.handle_remote_update(&from_host(3), |_| Some(5)).is_some());
        assert!(!clip.paste_blocked(), "text copied on the Host can be pasted there");

        assert_eq!(clip.poll_local_change(6, huge), Some(Err(TextTooLarge)));
        assert!(matches!(clip.poll_local_change(7, || Some("short".into())), Some(Ok(_))));
        assert!(!clip.paste_blocked());
        assert_eq!(clip.poll_local_change(8, huge), Some(Err(TextTooLarge)));
        clip.set_enabled(false, 8);
        assert!(!clip.paste_blocked(), "without sync the remote clipboard stands alone");
    }
}
