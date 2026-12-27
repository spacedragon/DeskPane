use std::{collections::HashMap, time::Instant};

use deskpane_protocol::{
    ClipboardAck, ClipboardImageAck, ClipboardImageOffer, ClipboardImageStage, ClipboardToggle, ClipboardUpdate,
    MAX_CLIPBOARD_TEXT_BYTES, MessageBody,
    WireMessage, framing::encode_frame,
};
use sha2::{Digest as _, Sha256};
use uuid::Uuid;

use super::paste::{PasteGate, Undelivered};
use crate::bridge::{ClipboardAccess, ClipboardText, PendingImage, PreparedImage, Unreadable};

/// Whether copied text may be read at this very moment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextAccess {
    Allowed,
    /// Text stays off until the session connects again. The session may still
    /// share images and files, which have grants of their own.
    Locked,
    /// Permission ended, and the user interface has yet to hear about it.
    Ended,
}

/// The parts of the bridge that desktop sync reads, so that tests can stand in
/// for the user's clipboard.
pub trait LocalClipboard {
    /// The count that a copy will have once it can be read. Also while the
    /// platform cannot tell whether something was copied: name the next count,
    /// so that a paste waits. An unchanged `change_count` alone means that
    /// nothing was copied.
    fn pending(&mut self) -> Option<i64>;
    /// Moves with every copy while the session has access, focused or not.
    fn change_count(&mut self) -> i64;
    /// An expected count for a conditional write after a download. Windows
    /// needs a known selection even when the logical count has not moved.
    fn download_count(&mut self) -> Option<i64> {
        (!cfg!(windows)).then(|| self.change_count())
    }
    /// Whether `change_count` also tells afterwards that something was copied
    /// while access was `Off`. It has to move then, or if the platform cannot
    /// tell. Until a platform can promise that, the first paste after access
    /// returned is refused, since it could insert something older.
    fn counts_while_off(&self) -> bool {
        true
    }
    /// Asked right before every `read_text`, which follows only if `Allowed`.
    /// A clipboard by itself has no permission to check, see `GuardedClipboard`.
    fn text_access(&mut self) -> TextAccess {
        TextAccess::Allowed
    }
    fn read_text(&mut self) -> ClipboardText;
    /// Asked only if there is no text or it is `Locked`, and only while images
    /// may be shared. An image that comes with text counts as none.
    /// `Ok(None)` means certainly no image. After `Unreadable` the controller
    /// asks again at the same count, and in the end refuses to paste.
    fn read_image(&mut self) -> Result<Option<PendingImage>, Unreadable> {
        Ok(None)
    }
    /// Called when the session gains or loses access, or the focus.
    fn set_access(&mut self, _access: ClipboardAccess) {}
    #[cfg(target_os = "linux")]
    fn set_linux_text_permission(&mut self, _permission: tokio::sync::watch::Receiver<()>) {}
    /// Bind Windows format checks to this turn. Only a held poll may inspect contents.
    #[cfg(windows)]
    fn set_windows_grants(&mut self, _grants: crate::transport::client::ClipboardGrants) {}
    #[cfg(windows)]
    fn check_windows_write(&mut self, _held: &super::clipboard_owner::Held) {}
    #[cfg(windows)]
    fn accepts_file_grant(&self, grant: &super::file_clipboard::FileGrant) -> bool {
        cfg!(test) && grant.is_live()
    }
    #[cfg(windows)]
    fn accepts_image_grant(&self, grant: &crate::transport::ImageGrant) -> bool {
        // Only in-memory test boards may omit the platform snapshot.
        cfg!(test) && grant.is_live()
    }
    #[cfg(windows)]
    fn accepts_text_grant(&self, grant: &crate::transport::TextGrant) -> bool {
        cfg!(test) && grant.is_live()
    }
    /// Windows may wait to open the clipboard. Keep the original offer and
    /// file channel available until the last native operation.
    #[cfg(windows)]
    fn write_fetched_files(
        &mut self,
        _paths: &[std::path::PathBuf],
        _expected: i64,
        _grant: &super::file_clipboard::FileGrant,
        _current: &dyn Fn() -> bool,
    ) -> Option<i64> {
        None
    }
    /// The new change count, or nothing if it failed.
    fn write_text(&mut self, _text: &str) -> Option<i64> {
        None
    }
    fn read_files(&mut self) -> Option<Vec<std::path::PathBuf>> {
        None
    }
    /// Writes only while the change count is still `expected`, so that a newer
    /// copy stays. Returns the count of this very write, never that of a copy
    /// made right after it, or nothing if it failed.
    fn write_files(&mut self, _paths: &[std::path::PathBuf], _expected: i64) -> Option<i64> {
        None
    }
    /// See `NativeBridge::clipboard_write_image`.
    fn write_image(&mut self, _image: PreparedImage, _expected: i64) -> Option<i64> {
        None
    }
}

/// Whether the Host takes images, as far as this side knows.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum ImageSharing {
    #[default]
    No,
    /// Until it is known, a copy without text counts as not readable yet.
    Unknown,
    Yes,
}

/// Something the user copied.
pub enum News {
    Text(Result<WireMessage, TextTooLarge>),
    Image { update_id: String, read: PendingImage },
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

fn digest(text: &str) -> String {
    Sha256::digest(text).iter().map(|byte| format!("{byte:02x}")).collect()
}

enum Look {
    Text(Result<WireMessage, TextTooLarge>),
    NoText,
}

/// All we keep for a paired Host while another is selected. An entry
/// means the Host had access, even if a later dial never completed.
#[derive(Debug)]
struct LastAccess {
    count: i64,
    counted: bool,
    newest: PasteGate,
}

/// Bidirectional plain-text clipboard sync state machine (matches Swift `ClipboardSyncManager`).
#[derive(Debug)]
pub struct ClipboardSyncController {
    pub local_device_id: String,
    pub enabled: bool,
    pub connected: bool,
    pub last_confirmed_host_seq: u64,
    pub last_synced_at: Option<Instant>,

    #[cfg(all(test, target_os = "linux"))]
    pub(crate) last_revoked_count: Option<i64>,
    last_observed_change_count: i64,
    suppressed_change_count: Option<i64>,
    /// The newest copy, whether the Host has it, and what a paste does.
    pub paste: PasteGate,
    pub images: ImageSharing,
    /// What the Host's clipboard had when we last knew, as a digest. Programs
    /// announce a copy more than once, and that does not make it newer.
    on_host: Option<String>,
    /// The copy that cannot be read yet, and how often we looked.
    busy: Option<(i64, u32)>,
    away: HashMap<String, LastAccess>,
    /// The Host that the rest is about, also while it is not connected.
    host: Option<String>,
    /// This Host was in sync with the clipboard at some time. Before that,
    /// nothing counts as missed.
    had_access: bool,
    /// See `LocalClipboard::counts_while_off`.
    counted: bool,
}

impl ClipboardSyncController {
    pub fn new(local_device_id: String, initial_change_count: i64) -> Self {
        Self {
            local_device_id,
            enabled: false,
            connected: false,
            last_confirmed_host_seq: 0,
            last_synced_at: None,
            #[cfg(all(test, target_os = "linux"))]
            last_revoked_count: None,
            last_observed_change_count: initial_change_count,
            suppressed_change_count: None,
            paste: PasteGate::default(),
            images: ImageSharing::No,
            on_host: None,
            busy: None,
            away: HashMap::new(),
            host: None,
            had_access: false,
            counted: true,
        }
    }

    /// Switch before dialing. Only this Host's own last count can tell
    /// whether the clipboard changed while it was away.
    pub fn for_host(&mut self, host_id: &str) {
        if self.host.as_deref() == Some(host_id) {
            return;
        }
        self.paste.reconnected();
        let newest = std::mem::take(&mut self.paste);
        if self.had_access && let Some(host) = self.host.take() {
            let (count, counted) = (self.last_observed_change_count, self.counted);
            self.away.insert(host, LastAccess { count, counted, newest });
        }
        self.host = Some(host_id.into());
        let previous = self.away.remove(host_id);
        self.had_access = previous.is_some();
        (self.last_observed_change_count, self.counted, self.paste) =
            previous.map_or((0, true, PasteGate::default()), |last| (last.count, last.counted, last.newest));
        self.on_host = None;
        self.suppressed_change_count = None;
        self.busy = None;
    }

    /// The same Host may come back with what it had before, so an outage does
    /// not forget that it missed a copy. The count matters only if `connected`.
    pub fn set_session_connected(
        &mut self,
        connected: bool,
        initial_enabled: bool,
        current_change_count: i64,
    ) {
        self.connected = connected;
        self.enabled = initial_enabled;
        self.on_host = None;
        self.paste.reconnected();
        self.paste.set_apart(connected && !initial_enabled);
        if !self.had_access {
            self.paste.settle();
        }
        if connected {
            if self.had_access && current_change_count != self.last_observed_change_count {
                self.paste.missed(Some(current_change_count), self.counted);
            }
            // Never dump pre-existing clipboard contents on connect.
            self.last_observed_change_count = current_change_count;
        }
        self.suppressed_change_count = None;
        if !connected {
            self.last_confirmed_host_seq = 0;
        }
    }

    /// Whatever is on the clipboard now is old news.
    pub fn rebaseline(&mut self, current_change_count: i64) {
        if self.paste.is_unread() {
            self.paste.interrupted(true);
        }
        self.last_observed_change_count = current_change_count;
        self.suppressed_change_count = None;
    }

    /// The session may use the clipboard from now on. What was copied before is
    /// not sent. If it had access earlier, that could be newer than what the
    /// Host has, and then a paste must not insert the older one. `counted` is
    /// `LocalClipboard::counts_while_off`.
    pub fn access_started(&mut self, current_change_count: i64, counted: bool) {
        self.counted = counted;
        if !counted || current_change_count != self.last_observed_change_count {
            self.paste.missed(Some(current_change_count), counted);
        } else {
            self.paste.interrupted(true);
        }
        self.rebaseline(current_change_count);
        if !std::mem::replace(&mut self.had_access, true) {
            self.paste.settle();
        }
    }

    /// Text stays off for this connection. What the Host does not have can
    /// never be sent again, so text holds up one paste and not all of them.
    /// If the Host takes `only_text`, there is no first access to wait for.
    pub fn text_stopped(&mut self, only_text: bool) {
        self.had_access |= only_text;
        self.paste.text_stopped();
    }

    /// Call before a paste while the session has no access to the clipboard,
    /// though the Host shares it. Then only the count can tell about a new
    /// copy. If it does not move without access, `counted` is false, and every
    /// return to the window may bring one. `only_text` means that this Host
    /// takes no images or files.
    pub fn look_without_access(&mut self, current_change_count: i64, counted: bool, only_text: bool) {
        self.counted = counted;
        if current_change_count != self.last_observed_change_count {
            self.paste.missed(Some(current_change_count), counted);
            self.last_observed_change_count = current_change_count;
        } else if counted {
            self.paste.interrupted(false);
        }
        if !counted {
            self.paste.missed_uncounted(only_text);
        }
    }

    /// The user may copy something elsewhere now.
    pub fn window_left(&mut self) {
        self.paste.may_have_copied();
    }

    /// The application put something of the Host on the clipboard. That is no
    /// copy of the user, and does not make up for one that the Host missed.
    pub fn host_files_written(&mut self, count: i64) {
        if self.paste.is_unread() {
            self.paste.interrupted(true);
        }
        self.suppressed_change_count = Some(count);
        self.last_observed_change_count = count;
    }

    /// The Host has not answered yet.
    pub fn unconfirmed(&self) -> bool {
        self.paste.in_flight().is_some()
    }

    pub(crate) fn pending_update_id(&self) -> Option<&str> {
        self.paste.in_flight()
    }

    /// Text that had not left yet was taken back along with the permission.
    pub fn withdrawn(&mut self) {
        self.on_host = None;
        self.paste.withdrawn();
    }

    pub fn set_enabled(&mut self, enabled: bool, current_change_count: i64) -> Option<WireMessage> {
        let changed = std::mem::replace(&mut self.enabled, enabled) != enabled;
        // The clipboards stand alone while sync is off. After that a paste
        // must not insert what is older than a copy that the Host missed.
        if current_change_count != self.last_observed_change_count {
            self.paste.missed(Some(current_change_count), self.counted);
        } else if changed {
            self.paste.interrupted(false);
            self.paste.may_have_copied();
        }
        self.paste.set_apart(!enabled);
        self.last_observed_change_count = current_change_count;
        if self.connected {
            Some(WireMessage::v1(MessageBody::ClipboardToggle(
                ClipboardToggle { enabled },
            )))
        } else {
            None
        }
    }

    /// Looks for what the user copied since the last time.
    pub fn poll(&mut self, local: &mut dyn LocalClipboard) -> Option<News> {
        // In this order, so that a copy completed in between is not missed.
        let pending = local.pending();
        let count = local.change_count();
        self.note_pending(pending, count);
        let before = self.last_observed_change_count;
        let mut locked = false;
        let read_text = || match local.text_access() {
            TextAccess::Allowed => local.read_text(),
            TextAccess::Locked => {
                locked = true;
                ClipboardText::None
            }
            // The copy stays news until access itself ends. A paste waits.
            TextAccess::Ended => ClipboardText::Busy,
        };
        let look = self.look(count, read_text)?;
        if locked {
            self.text_stopped(false);
        }
        match look {
            Look::Text(text) => Some(News::Text(text)),
            // The Host knows its files, which is all it gets of this copy.
            Look::NoText if locked && self.paste.is_offered(count) => None,
            Look::NoText if self.images == ImageSharing::Unknown && self.keep_looking(count) => {
                self.last_observed_change_count = before;
                self.paste.unread(count);
                None
            }
            Look::NoText => {
                let image = if self.images == ImageSharing::Yes { local.read_image() } else { Ok(None) };
                let read = match image {
                    Ok(Some(read)) => read,
                    Ok(None) if locked => {
                        self.paste.stopped(count);
                        return None;
                    }
                    Ok(None) => {
                        self.paste.nothing_to_send(count);
                        return None;
                    }
                    Err(Unreadable) if self.keep_looking(count) => {
                        self.last_observed_change_count = before;
                        self.paste.unread(count);
                        return None;
                    }
                    Err(Unreadable) => {
                        self.paste.refused(count, Undelivered::Failed, true);
                        return None;
                    }
                };
                let update_id = Uuid::new_v4().to_string();
                self.paste.sending(count, update_id.clone(), true);
                Some(News::Image { update_id, read })
            }
        }
    }

    /// An image of ours will not reach the Host.
    pub fn image_failed(&mut self, update_id: &str, reason: Undelivered) {
        self.paste.failed(update_id, reason);
    }

    /// The Host copied something before it heard of our image.
    pub fn image_superseded(&mut self, update_id: &str) {
        self.paste.superseded(update_id);
    }

    /// Whether the user of the Host copied this after all that we know of. An
    /// echo or a repetition is not news, and must not end an image of ours.
    pub fn is_news(&self, text: &ClipboardUpdate) -> bool {
        // The same conditions as in `handle_remote_update`.
        text.text.len() <= MAX_CLIPBOARD_TEXT_BYTES
            && self.is_newer(&text.source_device_id, text.host_seq.unwrap_or(0))
            && self.on_host != Some(digest(&text.text))
    }

    /// The same for an image.
    pub fn is_image_news(&self, image: &ClipboardImageOffer) -> bool {
        image.host_seq.is_some_and(|seq| self.is_newer(&image.source_device_id, seq))
            && self.on_host.as_ref() != Some(&image.sha256)
    }

    fn is_newer(&self, source: &str, host_seq: u64) -> bool {
        self.connected
            && self.enabled
            && source != self.local_device_id
            && (host_seq == 0 || host_seq > self.last_confirmed_host_seq)
    }

    /// The Host has this image, whether it arrives here or not.
    pub fn host_has_image(&mut self, sha256: &str) {
        self.on_host = Some(sha256.into());
    }

    /// The Host has something that we cannot recognize when it comes again.
    pub fn host_has_other(&mut self) {
        self.on_host = None;
    }

    /// False if the user copied something here that is newer, or that the Host
    /// takes later than its own copy.
    pub fn wants_host_image(&self, host_seq: Option<u64>) -> bool {
        self.connected
            && self.enabled
            && host_seq.is_some_and(|seq| seq > self.last_confirmed_host_seq)
            && !self.unconfirmed()
            && !self.paste.is_unread()
    }

    /// Polling can settle an unknown Windows baseline without moving the
    /// count. A timed-out paste alone cannot establish a safe starting point.
    #[cfg(windows)]
    pub(crate) fn host_image_download_count(
        &self, host_seq: Option<u64>, start: Option<i64>, local: &mut dyn LocalClipboard,
    ) -> Option<i64> {
        start.filter(|count| self.wants_host_image(host_seq) && local.download_count() == Some(*count))
    }

    /// An image of the Host is on the local clipboard.
    pub fn host_image_written(&mut self, host_seq: u64, count: i64) {
        self.last_confirmed_host_seq = self.last_confirmed_host_seq.max(host_seq);
        self.suppressed_change_count = Some(count);
        self.last_observed_change_count = count;
        self.paste.settle();
        self.last_synced_at = Some(Instant::now());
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
                } else {
                    self.paste.given_up();
                }
            }
            // The platform gave up on it.
            None if current_change_count == self.last_observed_change_count => self.paste.given_up(),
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
        match self.look(current_change_count, read_text)? {
            Look::Text(text) => Some(text),
            Look::NoText => {
                self.paste.nothing_to_send(current_change_count);
                None
            }
        }
    }

    fn look(&mut self, current_change_count: i64, read_text: impl FnOnce() -> ClipboardText) -> Option<Look> {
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
            ClipboardText::Text(text) if text.contains('\0') || deskpane_host::local::is_pairing_info(&text) => {
                self.paste.refused(current_change_count, Undelivered::Failed, false);
                return None;
            }
            ClipboardText::Text(text) => text,
            ClipboardText::TooLarge => {
                self.paste.refused(current_change_count, Undelivered::TooLarge, false);
                return Some(Look::Text(Err(TextTooLarge)));
            }
            #[cfg(target_os = "linux")]
            ClipboardText::Revoked => {
                #[cfg(test)]
                {
                    self.last_revoked_count = Some(current_change_count);
                }
                self.paste.refused(current_change_count, Undelivered::Failed, false);
                return None;
            }
            ClipboardText::Busy => {
                self.paste.refused(current_change_count, Undelivered::Failed, false);
                return None;
            }
            ClipboardText::None => return Some(Look::NoText),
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
            self.paste.refused(current_change_count, Undelivered::TooLarge, false);
            return Some(Look::Text(Err(TextTooLarge)));
        }
        if let MessageBody::ClipboardUpdate(update) = &message.body {
            self.on_host = Some(digest(&update.text));
        }
        self.paste.sending(current_change_count, update_id, false);
        Some(Look::Text(Ok(message)))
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
            self.on_host = Some(digest(&update.text));
            // See `poll_local_change` about NUL.
            let new_count = (!update.text.contains('\0')).then(|| write_text(&update.text))??;
            if seq > 0 {
                self.last_confirmed_host_seq = seq;
            }
            self.suppressed_change_count = Some(new_count);
            self.last_observed_change_count = new_count;
            // An update of ours that is still on its way may replace this
            // text on the Host again.
            if !self.unconfirmed() {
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
        }
        self.answered(&ack.update_id, ack.host_seq, ack.applied);
    }

    pub fn handle_host_image_ack(&mut self, ack: &ClipboardImageAck) {
        let applied = ack.stage == ClipboardImageStage::Applied;
        if applied {
            self.host_has_other();
        } else if ack.reason.as_deref() == Some("superseded") {
            // It may be files, which never end the wait here themselves.
            self.image_superseded(&ack.update_id);
        }
        self.answered(&ack.update_id, ack.host_seq, applied);
    }

    fn answered(&mut self, update_id: &str, host_seq: u64, applied: bool) {
        self.last_confirmed_host_seq = self.last_confirmed_host_seq.max(host_seq);
        if self.paste.answered(update_id, applied) && applied {
            self.last_synced_at = Some(Instant::now());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pairing_info_is_not_a_clipboard_update() {
        let mut clip = ClipboardSyncController::new("client".into(), 0);
        clip.set_session_connected(true, true, 0);
        let details = deskpane_host::local::Snapshot {
            code: Some("482913".into()),
            fingerprint: "ab".repeat(32),
            ..Default::default()
        }.pairing_info().replace("\r\n", "\n");
        assert!(clip.poll_local_change(1, || ClipboardText::Text(details)).is_none());
        assert!(clip.poll_local_change(2, || ClipboardText::Text("ordinary".into())).is_some());
    }
    use crate::model::paste::Paste;
    use ClipboardAccess::*;

    #[test]
    fn permission_lost_and_regained_while_unfocused_starts_over() {
        #[cfg(target_os = "macos")]
        crate::bridge::NativeBridge::isolate_test_process();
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
        #[cfg(target_os = "macos")]
        crate::bridge::NativeBridge::isolate_test_process();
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
        #[cfg(target_os = "macos")]
        crate::bridge::NativeBridge::isolate_test_process();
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
        #[cfg(target_os = "macos")]
        crate::bridge::NativeBridge::isolate_test_process();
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

    /// A clipboard whose state the test names.
    #[derive(Default)]
    struct Board {
        pending: Option<i64>,
        count: i64,
        text: Option<&'static str>,
        image: Option<Result<(), Unreadable>>,
    }

    impl LocalClipboard for Board {
        fn pending(&mut self) -> Option<i64> {
            self.pending
        }
        fn change_count(&mut self) -> i64 {
            self.count
        }
        fn read_text(&mut self) -> ClipboardText {
            ClipboardText::from_read(self.text.map(Into::into))
        }
        fn read_image(&mut self) -> Result<Option<PendingImage>, Unreadable> {
            match self.image {
                None => Ok(None),
                Some(Err(error)) => Err(error),
                Some(Ok(())) => Ok(Some(Box::new(|| {
                    Err(deskpane_host::clipboard_image::ImageError::TooLarge)
                }))),
            }
        }
    }

    fn with_access(counted: bool) -> ClipboardSyncController {
        let mut clip = ClipboardSyncController::new("client".into(), 0);
        clip.set_session_connected(true, true, 0);
        clip.images = ImageSharing::Yes;
        clip.access_started(0, counted);
        clip
    }

    fn copies(clip: &mut ClipboardSyncController, board: &mut Board, text: &'static str) -> String {
        board.count += 1;
        (board.text, board.image) = (Some(text), None);
        let Some(News::Text(Ok(WireMessage { body: MessageBody::ClipboardUpdate(update), .. }))) = clip.poll(board)
        else {
            panic!("{text} is not news")
        };
        assert_eq!(update.text, text);
        update.update_id
    }

    fn confirm(clip: &mut ClipboardSyncController, update_id: String) {
        clip.handle_host_ack(&ClipboardAck { update_id, host_seq: 1, applied: true, reason: None });
    }

    #[test]
    fn an_older_text_is_not_pasted_after_access_returned() {
        #[cfg(target_os = "macos")]
        crate::bridge::NativeBridge::isolate_test_process();
        for counted in [true, false] {
            for copied in [true, false] {
                let (mut clip, mut board) = (with_access(counted), Board::default());
                assert_eq!(clip.paste.paste(1), Paste::Now, "the first access hides nothing");
                let id = copies(&mut clip, &mut board, "one");
                confirm(&mut clip, id);
                assert_eq!(clip.paste.paste(1), Paste::Now);

                // Access ended and returned. The user may have copied between.
                board.count += i64::from(copied && counted);
                clip.access_started(board.count, counted);
                assert!(clip.poll(&mut board).is_none(), "never sent later");
                let expected = if copied || !counted { Paste::Refuse(Undelivered::Failed) } else { Paste::Now };
                assert_eq!(clip.paste.paste(2), expected, "counted={counted}, copied={copied}");
                // It stays so, until there is something newer.
                assert_eq!(clip.paste.paste(2), expected);

                let id = copies(&mut clip, &mut board, "two");
                assert_eq!(clip.paste.paste(2), Paste::Wait);
                confirm(&mut clip, id);
                assert_eq!(clip.paste.paste(2), Paste::Now);
            }
        }
    }

    #[test]
    fn a_copy_made_while_sync_was_off_is_not_replaced_by_an_older_one() {
        #[cfg(target_os = "macos")]
        crate::bridge::NativeBridge::isolate_test_process();
        // What the user copies before sync goes off, and while it is off.
        for (before, during) in [(false, false), (false, true), (true, false), (true, true)] {
            let (mut clip, mut board) = (with_access(true), Board::default());
            let id = copies(&mut clip, &mut board, "one");
            confirm(&mut clip, id);
            let late = before.then(|| copies(&mut clip, &mut board, "two"));
            clip.set_enabled(false, board.count);
            assert_eq!(clip.paste.paste(1), Paste::Now, "the Host's clipboard stands alone");
            board.count += i64::from(during);
            clip.set_enabled(true, board.count);
            clip.access_started(board.count, true);
            if let Some(late) = late {
                confirm(&mut clip, late);
            }
            assert!(clip.poll(&mut board).is_none(), "never sent later");
            let expected = if before || during { Paste::Refuse(Undelivered::Failed) } else { Paste::Now };
            assert_eq!(clip.paste.paste(2), expected, "before={before}, during={during}");
            let id = copies(&mut clip, &mut board, "three");
            confirm(&mut clip, id);
            assert_eq!(clip.paste.paste(2), Paste::Now);
        }
    }

    #[test]
    fn only_another_host_or_a_new_copy_ends_what_an_outage_left_behind() {
        #[cfg(target_os = "macos")]
        crate::bridge::NativeBridge::isolate_test_process();
        for (host, copied, late, expected) in [
            ("one", false, false, Paste::Now),
            ("one", true, false, Paste::Refuse(Undelivered::Failed)),
            ("one", false, true, Paste::Refuse(Undelivered::Failed)),
            ("two", true, true, Paste::Now),
        ] {
            let mut board = Board::default();
            let mut clip = ClipboardSyncController::new("client".into(), 0);
            clip.for_host("one");
            clip.set_session_connected(true, true, board.count);
            clip.access_started(board.count, true);
            let id = copies(&mut clip, &mut board, "old");
            confirm(&mut clip, id);
            let late = late.then(|| copies(&mut clip, &mut board, "late"));
            clip.set_session_connected(false, false, 0);
            clip.set_session_connected(false, false, 0);
            board.count += i64::from(copied);
            clip.for_host(host);
            // A session that never gets to use the clipboard, then another one.
            clip.set_session_connected(true, true, board.count);
            clip.set_enabled(false, board.count);
            clip.set_session_connected(false, false, 0);
            clip.for_host(host);
            clip.set_session_connected(true, true, board.count);
            if let Some(late) = late {
                confirm(&mut clip, late);
            }
            for _ in 0..3 {
                clip.access_started(board.count, true);
                assert!(clip.poll(&mut board).is_none(), "never sent later");
                assert_eq!(clip.paste.paste(1), expected, "{host}, {copied}");
            }
            let id = copies(&mut clip, &mut board, "new");
            assert_eq!(clip.paste.paste(1), Paste::Wait);
            confirm(&mut clip, id);
            assert_eq!(clip.paste.paste(1), Paste::Now);
        }
    }

    #[test]
    fn a_late_answer_does_not_release_a_paste_after_access_returned() {
        #[cfg(target_os = "macos")]
        crate::bridge::NativeBridge::isolate_test_process();
        let (mut clip, mut board) = (with_access(false), Board::default());
        let old = copies(&mut clip, &mut board, "one");
        assert_eq!(clip.paste.paste(1), Paste::Wait);
        clip.access_started(board.count, false);
        confirm(&mut clip, old);
        assert_eq!(clip.paste.outcome(), Some(Paste::Refuse(Undelivered::Failed)));
        // What the Host copies later is newer than anything here.
        let update = ClipboardUpdate {
            update_id: "host".into(),
            source_device_id: "host".into(),
            host_seq: Some(2),
            text: "theirs".into(),
        };
        clip.handle_remote_update(&update, |_| Some(board.count + 1)).unwrap();
        assert_eq!(clip.paste.paste(2), Paste::Now);
    }

    #[test]
    fn a_paste_waits_while_nobody_can_tell_what_was_copied() {
        #[cfg(target_os = "macos")]
        crate::bridge::NativeBridge::isolate_test_process();
        // The platform does not know whether something was copied.
        let (mut clip, mut board) = (with_access(true), Board::default());
        board.pending = Some(1);
        assert!(clip.poll(&mut board).is_none());
        assert_eq!(clip.paste.paste(1), Paste::Wait);
        board.pending = None;
        let id = copies(&mut clip, &mut board, "one");
        assert_eq!(clip.paste.outcome(), Some(Paste::Wait));
        confirm(&mut clip, id);
        assert_eq!(clip.paste.outcome(), Some(Paste::Now));

        // An image that cannot be read, for a while or for good.
        for recovers in [true, false] {
            board.count += 1;
            (board.text, board.image) = (None, Some(Err(Unreadable)));
            assert!(clip.poll(&mut board).is_none());
            assert_eq!(clip.paste.paste(1), Paste::Wait);
            if recovers {
                board.image = Some(Ok(()));
                let Some(News::Image { update_id, .. }) = clip.poll(&mut board) else { panic!("no image") };
                assert_eq!(clip.paste.outcome(), Some(Paste::Wait));
                confirm(&mut clip, update_id);
                assert_eq!(clip.paste.outcome(), Some(Paste::Now));
            } else {
                for _ in 0..MAX_LOOKS {
                    assert!(clip.poll(&mut board).is_none());
                }
                assert_eq!(clip.paste.outcome(), Some(Paste::Refuse(Undelivered::Failed)));
            }
        }
        // Certainly no image: what the Host has is all there is.
        board.count += 1;
        board.image = None;
        assert!(clip.poll(&mut board).is_none());
        assert_eq!(clip.paste.paste(1), Paste::Now);
    }

    /// A clipboard behind a permission, which counts how often text is read.
    struct Guarded {
        board: Board,
        access: TextAccess,
        reads: u32,
    }

    impl LocalClipboard for Guarded {
        fn pending(&mut self) -> Option<i64> {
            self.board.pending()
        }
        fn change_count(&mut self) -> i64 {
            self.board.change_count()
        }
        fn text_access(&mut self) -> TextAccess {
            self.access
        }
        fn read_text(&mut self) -> ClipboardText {
            self.reads += 1;
            self.board.read_text()
        }
        fn read_image(&mut self) -> Result<Option<PendingImage>, Unreadable> {
            self.board.read_image()
        }
    }

    #[test]
    fn locked_text_is_never_read_while_images_still_leave() {
        #[cfg(target_os = "macos")]
        crate::bridge::NativeBridge::isolate_test_process();
        for image_last in [false, true] {
            let mut clip = with_access(true);
            let mut local = Guarded { board: Board::default(), access: TextAccess::Locked, reads: 0 };
            let kinds = if image_last { [false, true] } else { [true, false] };
            for image in kinds {
                local.board.count += 1;
                local.board.text = (!image).then_some("private");
                local.board.image = image.then_some(Ok(()));
                match clip.poll(&mut local) {
                    Some(News::Image { update_id, .. }) if image => confirm(&mut clip, update_id),
                    None if !image => {}
                    _ => panic!("wrong news, image={image}"),
                }
                assert!(clip.poll(&mut local).is_none(), "one look per copy");
                if !image {
                    assert!(matches!(clip.paste.paste(1), Paste::Refuse(_)), "pasted something older");
                }
                assert_eq!(clip.paste.paste(1), Paste::Now, "one refusal per copy");
            }
            assert_eq!(local.reads, 0, "read locked text");

            // The next connection allows text. It gets no copy from before.
            clip.set_session_connected(false, false, 0);
            clip.set_session_connected(true, true, local.board.count);
            clip.access_started(local.board.count, true);
            local.access = TextAccess::Allowed;
            assert!(clip.poll(&mut local).is_none(), "sent an old copy");
            assert_eq!(local.reads, 0, "read an old copy");
            let expected = if image_last { Paste::Now } else { Paste::Refuse(Undelivered::Failed) };
            assert_eq!(clip.paste.paste(2), expected, "image_last={image_last}");

            local.board.count += 1;
            (local.board.text, local.board.image) = (Some("new"), None);
            let Some(News::Text(Ok(_))) = clip.poll(&mut local) else { panic!("the new copy is not news") };
            assert_eq!(local.reads, 1);
        }
    }

    #[test]
    fn text_is_not_read_after_permission_ended_and_a_paste_does_not_pass() {
        #[cfg(target_os = "macos")]
        crate::bridge::NativeBridge::isolate_test_process();
        let mut clip = with_access(true);
        let mut local = Guarded { board: Board::default(), access: TextAccess::Ended, reads: 0 };
        local.board.count = 1;
        local.board.text = Some("private");
        for _ in 0..3 {
            assert!(clip.poll(&mut local).is_none());
        }
        assert_eq!(local.reads, 0, "read text without permission");
        assert_eq!(clip.paste.paste(1), Paste::Wait, "the Host does not have this copy");

        // Permission returns. The copy from before stays here.
        clip.access_started(local.board.count, true);
        local.access = TextAccess::Allowed;
        assert_eq!(clip.paste.outcome(), Some(Paste::Refuse(Undelivered::Failed)));
        assert!(clip.poll(&mut local).is_none(), "sent an old copy");
        assert_eq!(local.reads, 0);
    }

    const STOPPED: Paste = Paste::Refuse(Undelivered::TextStopped);

    fn locked() -> (ClipboardSyncController, Guarded) {
        #[cfg(target_os = "macos")]
        crate::bridge::NativeBridge::isolate_test_process();
        (with_access(true), Guarded { board: Board::default(), access: TextAccess::Locked, reads: 0 })
    }

    #[test]
    fn an_image_on_its_way_still_holds_up_the_paste_after_the_notice() {
        for answered_first in [false, true] {
            let (mut clip, mut local) = locked();
            (local.board.count, local.board.image) = (1, Some(Ok(())));
            let Some(News::Image { update_id, .. }) = clip.poll(&mut local) else { panic!("no image") };
            (local.board.count, local.board.text, local.board.image) = (2, Some("private"), None);
            assert!(clip.poll(&mut local).is_none());
            if answered_first {
                confirm(&mut clip, update_id);
                assert_eq!(clip.paste.paste(1), STOPPED);
            } else {
                assert_eq!(clip.paste.paste(1), STOPPED);
                assert_eq!(clip.paste.paste(1), Paste::Wait, "the Host does not have the image yet");
                confirm(&mut clip, update_id);
                assert_eq!(clip.paste.outcome(), Some(Paste::Now));
            }
            assert_eq!(clip.paste.paste(1), Paste::Now);
            assert_eq!(local.reads, 0);
        }
    }

    #[test]
    fn a_waiting_paste_hears_only_about_the_copy_it_waited_for() {
        use crate::model::{input::InputSessionController, paste::{Settled, settle}};
        use deskpane_protocol::KeyCode;
        for newer in [false, true] {
            let (mut clip, mut local) = locked();
            let mut input = InputSessionController::default();
            input.set_video_signal_active(true);
            input.set_user_control_enabled(true);
            input.set_window_focused(true);
            input.set_host_state(true, true);
            let mut lease = ClipboardLease::default();
            lease.update(true, true);
            clip.images = ImageSharing::Unknown;
            (local.board.count, local.board.text) = (1, Some("private"));
            assert!(clip.poll(&mut local).is_none());
            input.handle_key(KeyCode::ControlLeft, true, false);
            let (mut msgs, is_paste) = input.handle_key(KeyCode::KeyV, true, false);
            assert!(is_paste);
            assert_eq!(clip.paste.paste(lease.generation()), Paste::Wait);
            input.withhold_paste(&mut msgs, true);

            // The Host takes no images after all.
            clip.images = ImageSharing::No;
            local.board.count += i64::from(newer);
            let (_, settled) = settle(&mut input, &mut clip, &mut local, &lease, Instant::now());
            if newer {
                assert_eq!(settled, Some(Settled::Refuse(Undelivered::Failed)));
                assert_eq!(clip.paste.paste(1), STOPPED, "nobody has heard about the newer copy");
            } else {
                assert_eq!(settled, Some(Settled::Refuse(Undelivered::TextStopped)));
            }
            assert_eq!(clip.paste.paste(1), Paste::Now);
            assert_eq!(local.reads, 0);
        }
    }

    #[test]
    fn without_access_only_the_count_or_a_return_to_the_window_tells() {
        let (mut clip, _) = locked();
        clip.text_stopped(false);
        for count in [0, 1, 2] {
            clip.look_without_access(count, true, true);
            if count != 0 {
                assert_eq!(clip.paste.paste(1), STOPPED);
                clip.look_without_access(count, true, true);
            }
            assert_eq!(clip.paste.paste(1), Paste::Now);
        }
        // Nobody counts. The first paste is never sure, nor one after the
        // user was elsewhere.
        for _ in 0..2 {
            clip.look_without_access(0, false, true);
            assert_eq!(clip.paste.paste(1), STOPPED);
            clip.look_without_access(0, false, true);
            assert_eq!(clip.paste.paste(1), Paste::Now);
            clip.window_left();
        }
        // Text that did not arrive before it stopped.
        let (mut clip, mut local) = locked();
        copies(&mut clip, &mut local.board, "late");
        clip.withdrawn();
        clip.text_stopped(false);
        assert_eq!(clip.paste.paste(1), STOPPED);
        assert_eq!(clip.paste.paste(1), Paste::Now);
    }

    #[test]
    fn files_the_host_knows_hold_up_no_paste_until_it_refuses_them() {
        for refused in [false, true] {
            let (mut clip, mut local) = locked();
            clip.text_stopped(false);
            local.board.count = 1;
            clip.paste.offered(1, "files".into());
            assert!(clip.poll(&mut local).is_none());
            assert_eq!(clip.paste.paste(1), Paste::Now);
            clip.paste.files_answered("files", !refused);
            if refused {
                assert_eq!(clip.paste.paste(1), STOPPED);
                assert_eq!(clip.paste.paste(1), Paste::Now);
            }
            // The notice does not make up for the missed copy later.
            clip.set_session_connected(false, false, 0);
            clip.set_session_connected(true, true, 1);
            clip.access_started(1, true);
            let expected = if refused { Paste::Refuse(Undelivered::Failed) } else { Paste::Now };
            for _ in 0..2 {
                assert_eq!(clip.paste.paste(2), expected);
            }
            assert_eq!(local.reads, 0);
        }
    }

    mod states;

    impl ClipboardSyncController {
        pub(crate) fn pending_text_id(&self) -> &str {
            self.pending_update_id().expect("expected a pending text update")
        }
    }
}
