use std::time::Instant;

use deskpane_protocol::{
    ClipboardAck, ClipboardToggle, ClipboardUpdate, MAX_CLIPBOARD_TEXT_BYTES, MessageBody,
    WireMessage, clipboard_text_fits_frame, clipboard_update_fits_frame,
};
use uuid::Uuid;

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

    last_observed_change_count: i64,
    suppressed_change_count: Option<i64>,
    pending_ack_update_id: Option<String>,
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
            last_observed_change_count: initial_change_count,
            suppressed_change_count: None,
            pending_ack_update_id: None,
        }
    }

    pub fn is_active(&self) -> bool {
        self.connected && self.enabled && self.controlling
    }

    pub fn has_pending_ack(&self) -> bool {
        self.pending_ack_update_id.is_some()
    }

    pub fn clear_pending_ack(&mut self) {
        self.pending_ack_update_id = None;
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
        self.last_observed_change_count = current_change_count;
        self.suppressed_change_count = None;
        if !controlling {
            self.pending_ack_update_id = None;
        }
    }

    /// Records a local clipboard mutation made by another DeskPane feature (such as file
    /// clipboard download) so plain-text polling skips that change count cleanly.
    pub fn note_external_write(&mut self, new_change_count: i64) {
        self.suppressed_change_count = Some(new_change_count);
        self.last_observed_change_count = new_change_count;
    }

    pub fn set_enabled(&mut self, enabled: bool, current_change_count: i64) -> Option<WireMessage> {
        self.enabled = enabled;
        self.last_observed_change_count = current_change_count;
        self.last_host_rejection = None;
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

    pub fn poll_local_change(
        &mut self,
        current_change_count: i64,
        read_text: impl FnOnce() -> Option<String>,
    ) -> Option<WireMessage> {
        if current_change_count == self.last_observed_change_count {
            return None;
        }
        self.last_observed_change_count = current_change_count;

        if self.suppressed_change_count == Some(current_change_count) {
            self.suppressed_change_count = None;
            return None;
        }

        if !self.is_active() {
            return None;
        }

        let text = read_text()?;
        if text.len() > MAX_CLIPBOARD_TEXT_BYTES
            || text.contains('\0')
            || !clipboard_text_fits_frame(&text)
        {
            return None;
        }

        let update = ClipboardUpdate {
            update_id: Uuid::new_v4().to_string(),
            source_device_id: self.local_device_id.clone(),
            host_seq: None,
            text,
        };
        if !clipboard_update_fits_frame(&update) {
            return None;
        }
        self.pending_ack_update_id = Some(update.update_id.clone());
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
        } else if update.text.len() > MAX_CLIPBOARD_TEXT_BYTES
            || !clipboard_update_fits_frame(update)
        {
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
            self.last_observed_change_count = new_count;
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
    /// awaited local update (unblocking any sync-before-paste barrier).
    pub fn handle_host_ack(&mut self, ack: &ClipboardAck) -> bool {
        if ack.host_seq > self.last_confirmed_host_seq {
            self.last_confirmed_host_seq = ack.host_seq;
        }
        let resolved = self.pending_ack_update_id.as_deref() == Some(ack.update_id.as_str());
        if resolved {
            self.pending_ack_update_id = None;
        }
        if ack.applied {
            self.last_host_rejection = None;
            if resolved {
                self.last_synced_at = Some(Instant::now());
            }
        } else {
            self.last_host_rejection = ack.reason.clone();
        }
        resolved
    }
}
