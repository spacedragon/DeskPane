//! Client-side file clipboard sync controller.
//!
//! Operates alongside `ClipboardSyncController` without disrupting plain-text clipboard
//! synchronization. Strictly refuses to publish or apply file clipboard metadata unless
//! the session is connected, clipboard sync is enabled, AND the Host negotiated
//! authorized `file_clipboard` capability.

use std::fs;
use std::path::PathBuf;
use std::time::Instant;

use deskpane_protocol::{
    FILE_CLIPBOARD_MAX_ITEMS, FileClipboardAck, FileClipboardItem, FileClipboardUpdate,
    MessageBody, WireMessage, validate_relative_transfer_path,
};
use uuid::Uuid;

#[derive(Debug)]
pub struct FileClipboardController {
    pub local_device_id: String,
    pub connected: bool,
    pub enabled: bool,
    pub remote_supported: bool,
    pub last_confirmed_host_seq: u64,
    pub last_synced_at: Option<Instant>,
    /// Latest local file paths announced to the Host.
    pub local_offer_paths: Vec<PathBuf>,
    /// Latest remote file clipboard offer received from the Host.
    pub remote_offer: Option<FileClipboardUpdate>,

    last_observed_change_count: i64,
    suppressed_change_count: Option<i64>,
}

impl FileClipboardController {
    pub fn new(local_device_id: String, initial_change_count: i64) -> Self {
        Self {
            local_device_id,
            connected: false,
            enabled: false,
            remote_supported: false,
            last_confirmed_host_seq: 0,
            last_synced_at: None,
            local_offer_paths: Vec::new(),
            remote_offer: None,
            last_observed_change_count: initial_change_count,
            suppressed_change_count: None,
        }
    }

    pub fn is_authorized(&self) -> bool {
        self.connected && self.enabled && self.remote_supported
    }

    pub fn set_session_state(
        &mut self,
        connected: bool,
        clipboard_enabled: bool,
        remote_supported: bool,
        current_change_count: i64,
    ) {
        self.connected = connected;
        self.enabled = clipboard_enabled;
        self.remote_supported = remote_supported;
        // Never dump pre-existing clipboard contents on connect.
        self.last_observed_change_count = current_change_count;
        self.suppressed_change_count = None;
        if !self.is_authorized() {
            self.local_offer_paths.clear();
            self.remote_offer = None;
        }
        if !connected {
            self.last_confirmed_host_seq = 0;
        }
    }

    pub fn set_enabled(&mut self, enabled: bool, current_change_count: i64) {
        self.enabled = enabled;
        self.last_observed_change_count = current_change_count;
        if !enabled {
            self.local_offer_paths.clear();
            self.remote_offer = None;
        }
    }

    /// Suppresses echo for the next pasteboard change after writing downloaded remote files.
    pub fn note_written_local_files(&mut self, new_change_count: i64) {
        self.suppressed_change_count = Some(new_change_count);
        self.last_observed_change_count = new_change_count;
    }

    /// Polls local file clipboard when `change_count` advances.
    /// Returns `Some(FileClipboardUpdate)` only when authorized and pasteboard holds real files/dirs.
    pub fn poll_local_files(
        &mut self,
        current_change_count: i64,
        read_files: impl FnOnce() -> Option<Vec<PathBuf>>,
    ) -> Option<WireMessage> {
        if current_change_count == self.last_observed_change_count {
            return None;
        }
        self.last_observed_change_count = current_change_count;

        if self.suppressed_change_count == Some(current_change_count) {
            self.suppressed_change_count = None;
            return None;
        }

        if !self.is_authorized() {
            return None;
        }

        // A new copy replaces the previous offer, including a plain-text copy.
        self.local_offer_paths.clear();
        let paths = read_files()?;
        if paths.is_empty() || paths.len() > FILE_CLIPBOARD_MAX_ITEMS {
            return None;
        }

        let mut items = Vec::new();
        let mut safe_paths = Vec::new();
        let mut total_bytes = 0u64;
        for path in paths {
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            // Never publish symlinks via file clipboard.
            if deskpane_host::file_transfer::path_safety::is_link(&meta) {
                continue;
            }
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if validate_relative_transfer_path(name).is_err() {
                continue;
            }
            let is_dir = meta.is_dir();
            let size_bytes = if is_dir { 0 } else { meta.len() };
            total_bytes = total_bytes.saturating_add(size_bytes);
            items.push(FileClipboardItem {
                item_id: (items.len() + 1) as u32,
                name: name.to_string(),
                is_dir,
                size_bytes,
            });
            safe_paths.push(path);
        }

        if items.is_empty() {
            return None;
        }

        self.local_offer_paths = safe_paths;
        self.last_synced_at = Some(Instant::now());

        Some(WireMessage::v1(MessageBody::FileClipboardUpdate(
            FileClipboardUpdate {
                update_id: Uuid::new_v4().to_string(),
                source_device_id: self.local_device_id.clone(),
                host_seq: None,
                items,
                total_bytes,
            },
        )))
    }

    pub fn handle_remote_update(&mut self, update: &FileClipboardUpdate) -> Option<WireMessage> {
        let seq = update.host_seq.unwrap_or(0);
        let ack = if !self.is_authorized() {
            FileClipboardAck {
                update_id: update.update_id.clone(),
                host_seq: seq,
                applied: false,
                reason: Some("file_clipboard_disabled".into()),
            }
        } else if update.source_device_id == self.local_device_id {
            FileClipboardAck {
                update_id: update.update_id.clone(),
                host_seq: seq,
                applied: false,
                reason: Some("echo_ignored".into()),
            }
        } else if seq > 0 && seq <= self.last_confirmed_host_seq {
            FileClipboardAck {
                update_id: update.update_id.clone(),
                host_seq: self.last_confirmed_host_seq,
                applied: false,
                reason: Some("stale_sequence".into()),
            }
        } else {
            if seq > 0 {
                self.last_confirmed_host_seq = seq;
            }
            self.remote_offer = Some(update.clone());
            self.last_synced_at = Some(Instant::now());
            FileClipboardAck {
                update_id: update.update_id.clone(),
                host_seq: self.last_confirmed_host_seq,
                applied: true,
                reason: None,
            }
        };

        if self.connected && ack.applied {
            Some(WireMessage::v1(MessageBody::FileClipboardAck(ack)))
        } else {
            None
        }
    }

    pub fn handle_host_ack(&mut self, ack: &FileClipboardAck) {
        if ack.reason.as_deref() == Some("file_transfer_revoked") {
            self.remote_supported = false;
            self.remote_offer = None;
            self.local_offer_paths.clear();
        }
        if ack.host_seq > self.last_confirmed_host_seq {
            self.last_confirmed_host_seq = ack.host_seq;
        }
        if ack.applied {
            self.last_synced_at = Some(Instant::now());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unauthorized_file_clipboard_never_leaks_and_suppresses_echo() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("demo.txt");
        fs::write(&file, b"abc").unwrap();

        let mut ctrl = FileClipboardController::new("mac-1".into(), 10);
        // Not connected / not authorized -> never publishes.
        assert!(
            ctrl.poll_local_files(11, || Some(vec![file.clone()]))
                .is_none()
        );

        ctrl.set_session_state(true, true, true, 11);
        // Same change count -> no initial dump.
        assert!(
            ctrl.poll_local_files(11, || Some(vec![file.clone()]))
                .is_none()
        );
        // New copy -> publishes FileClipboardUpdate.
        let msg = ctrl
            .poll_local_files(12, || Some(vec![file.clone()]))
            .unwrap();
        assert!(matches!(msg.body, MessageBody::FileClipboardUpdate(_)));

        // Echo suppression after local paste write.
        ctrl.note_written_local_files(13);
        assert!(
            ctrl.poll_local_files(13, || Some(vec![file.clone()]))
                .is_none()
        );

        assert!(ctrl.poll_local_files(14, || None).is_none());
        assert!(ctrl.local_offer_paths.is_empty());
        assert!(
            ctrl.poll_local_files(15, || Some(vec![file.clone()]))
                .is_some()
        );
        // Disabling clears offers immediately.
        ctrl.set_enabled(false, 14);
        assert!(ctrl.local_offer_paths.is_empty());
        assert!(ctrl.remote_offer.is_none());
    }
}
