use std::time::Instant;

use deskpane_protocol::{
    ClipboardAck, ClipboardToggle, ClipboardUpdate, MAX_CLIPBOARD_TEXT_BYTES, MessageBody,
    WireMessage,
};
use uuid::Uuid;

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
        if !connected {
            self.last_confirmed_host_seq = 0;
        }
    }

    pub fn set_enabled(&mut self, enabled: bool, current_change_count: i64) -> Option<WireMessage> {
        self.enabled = enabled;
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

        if !self.connected || !self.enabled {
            return None;
        }

        let text = read_text()?;
        if text.len() > MAX_CLIPBOARD_TEXT_BYTES {
            return None;
        }

        let update = ClipboardUpdate {
            update_id: Uuid::new_v4().to_string(),
            source_device_id: self.local_device_id.clone(),
            host_seq: None,
            text,
        };
        self.pending_ack_update_id = Some(update.update_id.clone());
        self.last_synced_at = Some(Instant::now());
        Some(WireMessage::v1(MessageBody::ClipboardUpdate(update)))
    }

    pub fn handle_remote_update(
        &mut self,
        update: &ClipboardUpdate,
        write_text: impl FnOnce(&str) -> i64,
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
            if seq > 0 {
                self.last_confirmed_host_seq = seq;
            }
            let new_count = write_text(&update.text);
            self.suppressed_change_count = Some(new_count);
            self.last_observed_change_count = new_count;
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
            self.last_synced_at = Some(Instant::now());
        }
    }
}
