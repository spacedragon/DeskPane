//! Client-side file clipboard sync controller.
//!
//! Operates alongside `ClipboardSyncController` without disrupting plain-text clipboard
//! synchronization. Strictly refuses to publish or apply file clipboard metadata unless
//! the session is connected, clipboard sync is enabled, AND the Host negotiated
//! authorized `file_clipboard` capability.

use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use deskpane_protocol::{
    FILE_CLIPBOARD_MAX_ITEMS, FileClipboardAck, FileClipboardItem, FileClipboardUpdate,
    MessageBody, WireMessage, validate_relative_transfer_path,
};
use parking_lot::{ReentrantMutex, ReentrantMutexGuard};
use tokio::sync::watch;
use uuid::Uuid;

use super::{
    clipboard::{ClipboardLease, LocalClipboard},
    clipboard_owner::{Attempt, Claim, Held},
};

/// A source may be dropped by a synchronous callback inside poll_write.
/// A nested drop must not wait on its own thread. Nested writes are denied.
#[derive(Debug, Default)]
struct FileGate {
    closing: AtomicBool,
    poll: ReentrantMutex<()>,
}

#[derive(Debug)]
pub(crate) struct FileSource {
    pub(crate) signal: watch::Sender<()>,
    gate: Arc<FileGate>,
}

impl Drop for FileSource {
    fn drop(&mut self) {
        // Stop admission first. Wait for at most one synchronous poll on
        // this gate, never for a future, the network, or a second gate.
        // The sender drops and wakes observers after releasing the guard.
        self.gate.closing.store(true, Ordering::Release);
        drop(self.gate.poll.lock());
    }
}

#[derive(Debug, Clone)]
pub struct FileGrant {
    pub(crate) signal: watch::Receiver<()>,
    gate: Arc<FileGate>,
}

impl FileSource {
    pub(crate) fn new() -> Self {
        Self { signal: watch::channel(()).0, gate: Arc::default() }
    }

    pub(crate) fn subscribe(&self) -> FileGrant {
        FileGrant { signal: self.signal.subscribe(), gate: self.gate.clone() }
    }
}

impl std::ops::Deref for FileGrant {
    type Target = watch::Receiver<()>;

    fn deref(&self) -> &Self::Target {
        &self.signal
    }
}

impl FileGrant {
    pub(crate) fn closing(&self) -> bool {
        self.gate.closing.load(Ordering::Acquire)
    }

    /// A source may already be waiting for an in-flight transport poll.
    /// Its watch sender stays open until that poll returns.
    #[cfg(windows)]
    pub(crate) fn is_live(&self) -> bool {
        self.signal.has_changed().is_ok() && !self.closing()
    }

    #[cfg(windows)]
    pub(crate) fn same_source(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.gate, &other.gate) && self.signal.same_channel(&other.signal)
    }

    fn enter(&self) -> Result<ReentrantMutexGuard<'_, ()>, Attempt> {
        let poll = &self.gate.poll;
        let guard = if poll.is_owned_by_current_thread() { None } else { poll.try_lock() };
        if self.closing() {
            return Err(Attempt::Lost);
        }
        guard.ok_or(Attempt::Busy)
    }
}

/// What a transfer of copied files rests on, from the click to the end: the
/// permission, the offer, and that no other session took the clipboard. Once
/// one of them ended, this never holds again. The user interface may not have
/// noticed yet, so the transfer itself asks before each step.
#[derive(Debug, Clone)]
pub(crate) struct Basis {
    grant: FileGrant,
    offer: FileGrant,
    claim: Arc<Claim>,
}

impl Basis {
    pub fn holds(&self) -> bool {
        self.grant.has_changed().is_ok() && self.offer.has_changed().is_ok() && self.claim.holds()
    }

    /// Check the original channels after acquiring the claim, including
    /// when a competing board operation only made the claim busy.
    pub(crate) fn try_hold(&self) -> Attempt {
        let attempt = self.claim.try_hold();
        if self.grant.has_changed().is_err() || self.offer.has_changed().is_err() {
            return Attempt::Lost;
        }
        attempt
    }

    pub(crate) fn try_submit<T>(&self, submit: impl FnOnce() -> T) -> Result<T, Attempt> {
        let _held = match self.try_hold() {
            Attempt::Held(held) => held,
            other => return Err(other),
        };
        Self::submit_held(&self.grant, &self.offer, submit)
    }

    /// The owner claim is already held. Never wait for either gate here.
    /// Both guards end on every return, including Pending and short writes.
    pub(crate) fn submit_held<T>(
        grant: &FileGrant, offer: &FileGrant, submit: impl FnOnce() -> T,
    ) -> Result<T, Attempt> {
        let _grant = grant.enter()?;
        let _offer = offer.enter()?;
        Ok(submit())
    }

    /// A busy claim is inconclusive. Only a lost claim ends the monitor.
    pub async fn ended(&mut self) {
        while !matches!(self.try_hold(), Attempt::Lost) {
            tokio::select! {
                _ = self.grant.signal.changed() => {}
                _ = self.offer.signal.changed() => {}
                () = tokio::time::sleep(Duration::from_millis(100)) => {}
            }
        }
    }
}

/// Files of the Host on their way to the local clipboard.
pub(crate) struct Fetch {
    pub offer: FileClipboardUpdate,
    pub basis: Basis,
    generation: u64,
    count: i64,
}

/// Files that the user copied here and sends to the Host.
pub(crate) struct Upload {
    pub sources: Vec<PathBuf>,
    pub basis: Basis,
}

#[derive(Debug)]
pub struct FileClipboardController {
    pub local_device_id: String,
    grant: Option<FileGrant>,
    pub last_confirmed_host_seq: u64,
    pub last_synced_at: Option<Instant>,
    /// Latest local file paths announced to the Host.
    pub local_offer_paths: Vec<PathBuf>,
    /// Latest remote file clipboard offer received from the Host.
    pub remote_offer: Option<FileClipboardUpdate>,
    /// Transfers of an offer end when this does.
    local_offer: Option<FileSource>,
    remote_offer_holds: Option<FileSource>,
    /// The change count that files of the Host are being fetched for.
    fetching: Option<i64>,

    last_observed_change_count: i64,
    suppressed_change_count: Option<i64>,
}

impl FileClipboardController {
    pub fn new(local_device_id: String, initial_change_count: i64) -> Self {
        Self {
            local_device_id,
            grant: None,
            last_confirmed_host_seq: 0,
            last_synced_at: None,
            local_offer_paths: Vec::new(),
            remote_offer: None,
            local_offer: None,
            remote_offer_holds: None,
            fetching: None,
            last_observed_change_count: initial_change_count,
            suppressed_change_count: None,
        }
    }

    pub fn is_authorized(&self) -> bool {
        self.grant().is_some()
    }

    pub(crate) fn grant(&self) -> Option<&FileGrant> {
        self.grant.as_ref().filter(|rx| rx.has_changed().is_ok())
    }

    pub(crate) fn reset(&mut self) {
        *self = Self::new(self.local_device_id.clone(), 0);
    }

    /// Each positive confirmation starts a fresh baseline, including a
    /// replacement grant that arrived before we processed the revocation.
    pub(crate) fn confirm(&mut self, grant: FileGrant, count: i64) {
        self.reset();
        self.grant = Some(grant);
        self.last_observed_change_count = count;
    }

    /// Another session had its turn. Offers of either side are void, and what
    /// was copied until now is not offered.
    pub(crate) fn turn_ended(&mut self, grant: Option<FileGrant>, count: i64) {
        match grant {
            Some(grant) => self.confirm(grant, count),
            None => self.reset(),
        }
    }

    fn basis(&self, offer: Option<&FileSource>, lease: &ClipboardLease, claim: &Arc<Claim>) -> Option<Basis> {
        Some(Basis {
            grant: self.grant().filter(|_| lease.permitted())?.clone(),
            offer: offer?.subscribe(),
            claim: claim.clone(),
        })
    }

    /// Call when the user asks for the files that the Host offers.
    pub(crate) fn fetch_for_clipboard(
        &mut self, lease: &ClipboardLease, claim: &Arc<Claim>, local: &mut dyn LocalClipboard,
        #[cfg(windows)] (generation, selection): (u64, Option<i64>),
    ) -> Option<Fetch> {
        #[cfg(windows)]
        if !lease.holds(generation) || !local.accepts_file_grant(self.grant()?) {
            return None;
        }
        // A failed probe must leave the offer and any earlier fetch intact.
        let count = local.download_count()?;
        #[cfg(windows)]
        if selection != Some(count) {
            return None;
        }
        self.begin_fetch(lease, claim, count)
    }

    pub(crate) fn begin_fetch(&mut self, lease: &ClipboardLease, claim: &Arc<Claim>, count: i64) -> Option<Fetch> {
        self.end_older_fetch(count);
        self.fetching = Some(count);
        Some(Fetch {
            offer: self.remote_offer.clone()?,
            basis: self.basis(self.remote_offer_holds.as_ref(), lease, claim)?,
            generation: lease.generation(),
            count,
        })
    }

    /// Files that were asked for at another count cannot go on the clipboard
    /// any more. The Host still offers them.
    fn end_older_fetch(&mut self, count: i64) {
        if self.fetching.take_if(|fetching| *fetching != count).is_some() && self.remote_offer.is_some() {
            self.remote_offer_holds = Some(FileSource::new());
        }
    }

    /// Call when the user sends the files that were offered to the Host.
    /// Nothing if something else was copied since.
    pub(crate) fn begin_upload(&self, lease: &ClipboardLease, claim: &Arc<Claim>, count: i64) -> Option<Upload> {
        Some(Upload {
            basis: self
                .basis(self.local_offer.as_ref(), lease, claim)
                .filter(|_| count == self.last_observed_change_count)?,
            sources: self.local_offer_paths.clone(),
        })
    }

    /// The Host has these files, or the clipboard does not hold them any more.
    pub(crate) fn end_local_offer(&mut self) {
        self.local_offer_paths.clear();
        self.local_offer = None;
    }

    /// The files are here. They go on the clipboard only if the session had it
    /// all the time and nobody copied anything since. Returns whether they do.
    pub(crate) fn finish_fetch(
        &mut self,
        fetch: &Fetch,
        paths: &[PathBuf],
        lease: &ClipboardLease,
        local: &mut dyn LocalClipboard,
        _held: &Held,
    ) -> bool {
        if !fetch.basis.holds() || !lease.holds(fetch.generation) {
            return false;
        }
        #[cfg(windows)]
        let written = {
            let Basis { grant, offer, .. } = &fetch.basis;
            if !self.grant().is_some_and(|active| active.same_source(grant)) {
                return false;
            }
            // Held protects the checked claim. Never take either poll lock
            // across an open, delayed rendering or publication.
            let current = || lease.holds(fetch.generation) && grant.is_live() && offer.is_live();
            local.write_fetched_files(paths, fetch.count, grant, &current)
        };
        #[cfg(not(windows))]
        let written = local.write_files(paths, fetch.count);
        let Some(count) = written else { return false };
        self.note_written_local_files(count);
        self.remote_offer = None;
        self.remote_offer_holds = None;
        true
    }

    /// The newest count that was looked at, or written by `finish_fetch`.
    pub(crate) fn observed_count(&self) -> i64 {
        self.last_observed_change_count
    }

    /// Suppresses echo for the next pasteboard change after writing downloaded remote files.
    /// They replaced what was offered from here.
    pub fn note_written_local_files(&mut self, new_change_count: i64) {
        self.end_local_offer();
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

        self.end_older_fetch(current_change_count);
        // A new copy replaces the previous offer, including a plain-text copy.
        self.end_local_offer();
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
        let update_id = Uuid::new_v4().to_string();
        self.local_offer = Some(FileSource::new());
        self.last_synced_at = Some(Instant::now());

        Some(WireMessage::v1(MessageBody::FileClipboardUpdate(
            FileClipboardUpdate {
                update_id,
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
            self.remote_offer_holds = Some(FileSource::new());
            self.last_synced_at = Some(Instant::now());
            FileClipboardAck {
                update_id: update.update_id.clone(),
                host_seq: self.last_confirmed_host_seq,
                applied: true,
                reason: None,
            }
        };

        if ack.applied {
            Some(WireMessage::v1(MessageBody::FileClipboardAck(ack)))
        } else {
            None
        }
    }

    pub fn handle_host_ack(&mut self, ack: &FileClipboardAck) {
        if !ack.applied {
            // The connection knows which grant this is about, and ended it. A
            // later grant has nothing to do with an old answer.
            if !self.is_authorized() {
                self.reset();
            }
            return;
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

    #[cfg(windows)]
    #[test]
    fn placement_rechecks_the_original_grant_and_offer_independently() {
        use crate::bridge::ClipboardText;
        use crate::model::clipboard_owner::{ClipboardOwner, Turn};

        struct Waiting(FileSource);
        impl LocalClipboard for Waiting {
            fn pending(&mut self) -> Option<i64> { None }
            fn change_count(&mut self) -> i64 { 7 }
            fn read_text(&mut self) -> ClipboardText { unreachable!() }
            fn write_fetched_files(
                &mut self, _: &[PathBuf], expected: i64, grant: &FileGrant, current: &dyn Fn() -> bool,
            ) -> Option<i64> {
                assert_eq!(expected, 7);
                assert!(current());
                let original = self.0.subscribe();
                let replacing_grant = grant.same_source(&original);
                // Simulate replacement during an open. Cancellation must not
                // have to wait for a poll lock owned by this operation.
                assert!(!original.gate.poll.is_owned_by_current_thread());
                assert!(original.gate.poll.try_lock().is_some());
                self.0 = FileSource::new();
                assert_eq!(grant.is_live(), !replacing_grant);
                assert!(!current());
                None
            }
        }

        for replace_grant in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let mut owner = ClipboardOwner::new(Some(dir.path().join("owner")));
            let Turn::Taken { held, .. } = owner.check(|| true, Some("host"), true) else { panic!() };
            let mut lease = ClipboardLease::default();
            lease.update(true, true);
            let source = FileSource::new();
            let mut files = FileClipboardController::new("client".into(), 7);
            files.confirm(source.subscribe(), 7);
            files.handle_remote_update(&FileClipboardUpdate {
                update_id: "copy".into(), source_device_id: "host".into(), host_seq: Some(1),
                items: vec![], total_bytes: 0,
            }).unwrap();
            let fetch = files.begin_fetch(&lease, owner.claim().unwrap(), 7).unwrap();
            let target = if replace_grant { source } else { files.remote_offer_holds.take().unwrap() };
            let mut board = Waiting(target);
            assert!(!files.finish_fetch(&fetch, &["file".into()], &lease, &mut board, &held));
            assert_eq!(fetch.basis.grant.is_live(), !replace_grant);
            assert_eq!(fetch.basis.offer.is_live(), replace_grant);
            assert!(files.suppressed_change_count.is_none());
        }
    }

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

        let source = FileSource::new();
        ctrl.confirm(source.subscribe(), 11);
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
        ctrl.reset();
        assert!(ctrl.local_offer_paths.is_empty());
        assert!(ctrl.remote_offer.is_none());
    }
}
