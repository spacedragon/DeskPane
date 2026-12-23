use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant};

use deskpane_protocol::{
    clipboard_update_fits_frame, ClipboardAck, ClipboardUpdate, MAX_CLIPBOARD_TEXT_BYTES,
};
use uuid::Uuid;

const MAX_PENDING_ECHOES: usize = 8;

/// Maximum window during which an unmatched OS echo notification is suppressed on
/// backends that do not filter self-writes by clipboard owner/sequence. Expired
/// records are pruned so a later genuine local copy of the same text is never lost.
pub const ECHO_SUPPRESSION_TTL: Duration = Duration::from_millis(750);

#[derive(Debug, Clone)]
struct PendingEcho {
    text: String,
    expires_at: Instant,
}

/// Coordinates bidirectional plain-text clipboard synchronization on the Host.
///
/// Design invariants:
/// - Host assigns strictly increasing `host_seq` to all accepted updates in both directions.
/// - On backends whose OS clipboard listener already filters DeskPane's own writes (e.g.
///   Win32 `GetClipboardOwner()` + `GetClipboardSequenceNumber()`), no unconsumed text
///   echo records are retained, so a genuine local re-copy of an earlier remote value is
///   always forwarded immediately.
/// - On backends that emit synthetic echo notifications on self-writes, bounded FIFO
///   echo suppression with TTL expiry prevents re-broadcasting remote text even under
///   consecutive rapid copies while expiring unmatched records automatically.
/// - Failed OS writes roll back their pending echo entry and never advance `host_seq` or
///   poison `last_broadcast_text`.
/// - Preserves Unicode (including Chinese and emoji surrogate/ZWJ sequences) and newlines,
///   including empty strings, up to 64 KiB UTF-8 within the 128 KiB wire frame budget.
#[derive(Debug, Default)]
pub struct ClipboardCoordinator {
    host_seq: u64,
    /// True when the OS clipboard listener already filters DeskPane's own writes.
    filters_self_writes: bool,
    /// Pending OS echo notifications expected from remote writes in FIFO order.
    pending_echoes: VecDeque<PendingEcho>,
    /// Text both sides last agreed on, and when. One copy can cause several OS
    /// notifications in a row, but the same text later is a copy of its own.
    last_broadcast_text: Option<(String, Instant)>,
}

impl ClipboardCoordinator {
    pub fn with_self_write_filter(filters_self_writes: bool) -> Self {
        Self {
            filters_self_writes,
            ..Self::default()
        }
    }

    pub fn current_seq(&self) -> u64 {
        self.host_seq
    }

    fn prune_expired_echoes(&mut self, now: Instant) {
        self.pending_echoes.retain(|entry| entry.expires_at > now);
    }

    /// Validates an incoming update before writing it to the local OS clipboard.
    pub fn validate_remote_update(
        &self,
        update: &ClipboardUpdate,
        disabled_reason: Option<&str>,
    ) -> Result<(), ClipboardAck> {
        if let Some(reason) = disabled_reason {
            return Err(ClipboardAck {
                update_id: update.update_id.clone(),
                host_seq: self.host_seq,
                applied: false,
                reason: Some(reason.to_string()),
            });
        }

        // It arrived in a frame, so only the limit of the text itself is left to check.
        if update.text.len() > MAX_CLIPBOARD_TEXT_BYTES {
            return Err(ClipboardAck {
                update_id: update.update_id.clone(),
                host_seq: self.host_seq,
                applied: false,
                reason: Some("payload_too_large".to_string()),
            });
        }

        Ok(())
    }

    /// Records an expected OS echo right before writing remote text into the local clipboard.
    /// Must be paired with `finish_remote_write` once the OS write finishes.
    pub fn begin_remote_write(&mut self, text: &str) {
        self.begin_remote_write_at(text, Instant::now());
    }

    /// Deterministic clock variant of `begin_remote_write` for tests.
    pub fn begin_remote_write_at(&mut self, text: &str, now: Instant) {
        if self.filters_self_writes {
            return;
        }
        self.prune_expired_echoes(now);
        if self.pending_echoes.len() >= MAX_PENDING_ECHOES {
            self.pending_echoes.pop_front();
        }
        self.pending_echoes.push_back(PendingEcho {
            text: text.to_string(),
            expires_at: now + ECHO_SUPPRESSION_TTL,
        });
    }

    /// Finalizes a remote write after the OS clipboard write succeeds or fails.
    /// On failure, rolls back the pending echo and leaves `host_seq` and `last_broadcast_text`
    /// untouched so future local copies are never mistakenly suppressed.
    pub fn finish_remote_write(
        &mut self,
        update: &ClipboardUpdate,
        write_result: Result<(), String>,
    ) -> ClipboardAck {
        match write_result {
            Ok(()) => {
                self.host_seq += 1;
                self.last_broadcast_text = Some((update.text.clone(), Instant::now()));
                ClipboardAck {
                    update_id: update.update_id.clone(),
                    host_seq: self.host_seq,
                    applied: true,
                    reason: None,
                }
            }
            Err(reason) => {
                if let Some(pos) = self
                    .pending_echoes
                    .iter()
                    .rposition(|pending| pending.text == update.text)
                {
                    self.pending_echoes.remove(pos);
                }
                ClipboardAck {
                    update_id: update.update_id.clone(),
                    host_seq: self.host_seq,
                    applied: false,
                    reason: Some(reason),
                }
            }
        }
    }

    /// Convenience helper for synchronous callers/tests: validates, records echo, and commits.
    pub fn handle_remote_update(
        &mut self,
        update: &ClipboardUpdate,
        clipboard_enabled: bool,
    ) -> (ClipboardAck, bool) {
        let disabled_reason = (!clipboard_enabled).then_some("clipboard_sync_disabled");
        if let Err(ack) = self.validate_remote_update(update, disabled_reason) {
            return (ack, false);
        }
        self.begin_remote_write(&update.text);
        let ack = self.finish_remote_write(update, Ok(()));
        (ack, true)
    }

    /// Processes a local OS clipboard change notification (`WM_CLIPBOARDUPDATE`).
    /// Returns `Some(ClipboardUpdate)` if it should be broadcast to the connected Client.
    pub fn handle_local_change(
        &mut self,
        host_id: &str,
        text: String,
        clipboard_enabled: bool,
    ) -> Option<ClipboardUpdate> {
        self.handle_local_change_at(host_id, text, clipboard_enabled, Instant::now())
    }

    /// Deterministic clock variant of `handle_local_change` for tests.
    pub fn handle_local_change_at(
        &mut self,
        host_id: &str,
        text: String,
        clipboard_enabled: bool,
        now: Instant,
    ) -> Option<ClipboardUpdate> {
        self.prune_expired_echoes(now);
        if let Some(idx) = self
            .pending_echoes
            .iter()
            .position(|expected_echo| expected_echo.text == text)
        {
            // Discard this echo and any older coalesced/superseded remote echoes while
            // keeping newer pending writes intact so consecutive remote copies never echo back.
            self.pending_echoes.drain(..=idx);
            return None;
        }
        // A genuine local copy supersedes any un-delivered remote echoes.
        self.pending_echoes.clear();

        if !clipboard_enabled {
            return None;
        }

        // Ignore duplicate OS notifications with identical content.
        if self.last_broadcast_text.as_ref().is_some_and(|(last, at)| {
            *last == text && now.saturating_duration_since(*at) < ECHO_SUPPRESSION_TTL
        }) {
            return None;
        }

        let update = ClipboardUpdate {
            update_id: Uuid::new_v4().to_string(),
            source_device_id: host_id.to_string(),
            host_seq: Some(self.host_seq + 1),
            text: text.clone(),
        };
        if !clipboard_update_fits_frame(&update) {
            self.last_broadcast_text = None;
            return None;
        }

        self.host_seq += 1;
        self.last_broadcast_text = Some((text, now));
        Some(update)
    }

    /// Notes that the local clipboard changed to non-text content (such as files or an image),
    /// so re-copying the previous text later is broadcast again.
    pub fn note_local_non_text_change(&mut self) {
        self.last_broadcast_text = None;
    }

    /// Resets session-local duplicate tracking on reconnect or control pause so newly copied
    /// text after resuming is always forwarded.
    pub fn reset_for_new_session(&mut self) {
        self.pending_echoes.clear();
        self.last_broadcast_text = None;
    }
}

/// Numbers every change of who may share the clipboard. A copy is only sent under the
/// number it was captured with, so a permission that was withdrawn and given back at
/// once does not cover it. Changes for one device leave the others alone.
#[derive(Debug)]
pub(crate) struct ClipboardEpochs {
    latest: u64,
    everyone: u64,
    text: HashMap<String, u64>,
    files: HashMap<String, u64>,
}

impl Default for ClipboardEpochs {
    fn default() -> Self {
        Self { latest: 1, everyone: 1, text: HashMap::new(), files: HashMap::new() }
    }
}

impl ClipboardEpochs {
    /// Text and files, of one device or of all.
    pub fn retire(&mut self, client_id: Option<&str>) {
        self.latest += 1;
        match client_id {
            Some(id) => { self.text.insert(id.into(), self.latest); }
            None => self.everyone = self.latest,
        }
    }

    pub fn retire_files(&mut self, client_id: &str) {
        self.latest += 1;
        self.files.insert(client_id.into(), self.latest);
    }

    pub fn text(&self, client_id: &str) -> u64 {
        self.text.get(client_id).copied().unwrap_or(0).max(self.everyone)
    }

    pub fn files(&self, client_id: &str) -> u64 {
        self.files.get(client_id).copied().unwrap_or(0).max(self.text(client_id))
    }
}
