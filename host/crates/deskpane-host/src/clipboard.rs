use deskpane_protocol::{ClipboardAck, ClipboardUpdate, MAX_CLIPBOARD_TEXT_BYTES};
use uuid::Uuid;

/// Only a refusal known to precede any clipboard change rules out an echo.
#[derive(Debug)]
pub(crate) enum WriteFailure {
    NotWritten(String),
    Uncertain(String),
}

impl WriteFailure {
    pub(crate) fn direct(reason: String) -> Self {
        // desktop/windows.rs returns these before EmptyClipboard. Other errors
        // can follow a partial change. Never infer this from a helper's ACK.
        match reason.as_str() {
            "OpenClipboard failed" | "clipboard unavailable in service mode" => Self::NotWritten(reason),
            _ => Self::Uncertain(reason),
        }
    }

    pub(crate) fn reason(self) -> String {
        match self {
            Self::NotWritten(reason) | Self::Uncertain(reason) => reason,
        }
    }
}

/// Coordinates bidirectional plain-text clipboard synchronization on the Host.
///
/// Design invariants:
/// - Host assigns strictly increasing `host_seq` to all accepted updates in both directions.
/// - Echo suppression prevents re-broadcasting text that was just written from a remote client.
/// - Preserves Unicode and newlines, including empty strings, up to 64 KiB UTF-8.
#[derive(Debug, Default)]
pub struct ClipboardCoordinator {
    host_seq: u64,
    /// When we write text received from a remote client into the local OS clipboard,
    /// the OS emits `WM_CLIPBOARDUPDATE`. We suppress one matching local notification.
    pending_echo_suppression: Option<String>,
    last_broadcast_text: Option<String>,
}

impl ClipboardCoordinator {
    pub fn current_seq(&self) -> u64 {
        self.host_seq
    }

    /// Processes an incoming update from the connected macOS Client.
    /// Returns `(ack, should_write_to_os)`.
    pub fn handle_remote_update(
        &mut self,
        update: &ClipboardUpdate,
        clipboard_enabled: bool,
    ) -> (ClipboardAck, bool) {
        let (ack, write) = self.prepare_remote_update(update, clipboard_enabled);
        if write {
            // Callers without write feedback still need immediate suppression.
            self.pending_echo_suppression = Some(update.text.clone());
            self.last_broadcast_text = Some(update.text.clone());
        }
        (ack, write)
    }

    pub(crate) fn prepare_remote_update(
        &mut self,
        update: &ClipboardUpdate,
        clipboard_enabled: bool,
    ) -> (ClipboardAck, bool) {
        if !clipboard_enabled {
            return (
                ClipboardAck {
                    update_id: update.update_id.clone(),
                    host_seq: self.host_seq,
                    applied: false,
                    reason: Some("clipboard_sync_disabled".to_string()),
                },
                false,
            );
        }

        if update.text.len() > MAX_CLIPBOARD_TEXT_BYTES {
            return (
                ClipboardAck {
                    update_id: update.update_id.clone(),
                    host_seq: self.host_seq,
                    applied: false,
                    reason: Some("payload_too_large".to_string()),
                },
                false,
            );
        }

        self.host_seq += 1;

        (
            ClipboardAck {
                update_id: update.update_id.clone(),
                host_seq: self.host_seq,
                applied: true,
                reason: None,
            },
            true,
        )
    }

    /// The session cannot consume a local notification until this write returns.
    /// Leave an earlier echo intact if this attempt never touched the board.
    pub(crate) fn finish_write(
        &mut self,
        ack: &mut ClipboardAck,
        text: String,
        result: Result<(), WriteFailure>,
    ) {
        if ack.host_seq == self.host_seq && !matches!(result, Err(WriteFailure::NotWritten(_))) {
            self.pending_echo_suppression = Some(text);
        }
        if let Err(failure) = result {
            ack.applied = false;
            ack.reason = Some(failure.reason());
        }
    }

    /// The native foreground relay rejects its own window's selections before
    /// publishing. Keep duplicate tracking only until another copy replaces
    /// this successful write. Unknown handoffs still need content suppression.
    #[cfg(windows)]
    pub(crate) fn owner_filtered(&mut self, ack: &ClipboardAck) {
        if ack.applied && ack.host_seq == self.host_seq {
            self.last_broadcast_text = self.pending_echo_suppression.take();
        }
    }

    /// Processes a local Windows clipboard change notification (`WM_CLIPBOARDUPDATE`).
    /// Returns `Some(ClipboardUpdate)` if it should be broadcast to the connected Client.
    pub fn handle_local_change(
        &mut self,
        host_id: &str,
        text: String,
        clipboard_enabled: bool,
    ) -> Option<ClipboardUpdate> {
        if let Some(expected_echo) = self.pending_echo_suppression.as_ref() {
            if expected_echo == &text {
                self.pending_echo_suppression = None;
                return None;
            }
            // Local user copied something different before the echo fired; clear suppression.
            self.pending_echo_suppression = None;
        }

        if !clipboard_enabled || crate::local::is_pairing_info(&text) {
            return None;
        }

        if text.len() > MAX_CLIPBOARD_TEXT_BYTES {
            return None;
        }

        // Ignore duplicate OS notifications with identical content.
        if self.last_broadcast_text.as_deref() == Some(text.as_str()) {
            return None;
        }

        self.host_seq += 1;
        self.last_broadcast_text = Some(text.clone());

        Some(ClipboardUpdate {
            update_id: Uuid::new_v4().to_string(),
            source_device_id: host_id.to_string(),
            host_seq: Some(self.host_seq),
            text,
        })
    }

    /// Shared by text and images, so that the client can order them.
    pub(crate) fn next_seq(&mut self) -> u64 {
        self.host_seq += 1;
        self.host_seq
    }

    /// False for the echo of a remote update and for repeated notifications.
    pub(crate) fn is_news(&self, text: &str) -> bool {
        self.pending_echo_suppression.as_deref() != Some(text)
            && self.last_broadcast_text.as_deref() != Some(text)
    }

    /// Something else replaced the last text, so copying it again counts.
    pub(crate) fn forget_last(&mut self) {
        self.last_broadcast_text = None;
    }

    /// Resets session-local duplicate tracking on reconnect so newly copied text in a fresh
    /// session is always forwarded.
    pub fn reset_for_new_session(&mut self) {
        self.pending_echo_suppression = None;
        self.last_broadcast_text = None;
    }
}

#[cfg(test)]
mod tests;
