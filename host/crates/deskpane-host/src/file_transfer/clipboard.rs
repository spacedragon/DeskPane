//! Authorized file clipboard metadata coordinator.
//!
//! Coordinates file copy/paste metadata between paired peers while:
//! - Never leaking file clipboard contents to unauthorized or disabled sessions,
//! - Never interfering with plain-text clipboard sync (`ClipboardCoordinator`),
//! - Keeping local file paths private until an authorized fetch occurs, and
//! - Immediately wiping pending offers on permission revocation or disconnect.

use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use deskpane_protocol::{
    validate_relative_transfer_path, FileClipboardAck, FileClipboardItem, FileClipboardUpdate,
    FILE_CLIPBOARD_MAX_ITEMS,
};
use uuid::Uuid;

struct Offer {
    update_id: String,
    generation: u64,
    paths: Vec<PathBuf>,
    // Moving to the next copy keeps accepted downloads alive. Clearing
    // permission drops the only strong reference, even on rapid re-grant.
    grant: Arc<()>,
}

/// Host-wide authorized store of active file clipboard offers so a client's
/// dedicated file-transfer connection can pull copied files without exposing
/// raw Host paths or carrying bulk data over the desktop control stream.
#[derive(Clone, Default)]
pub struct FileClipboardOfferStore {
    inner: Arc<Mutex<HashMap<String, Offer>>>,
}

impl FileClipboardOfferStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers the latest offer for `client_id`, replacing any previous offer for that client.
    pub fn set_offer(&self, client_id: &str, update_id: String, generation: u64, paths: Vec<PathBuf>) {
        let mut map = self.inner.lock().unwrap();
        let grant = map.remove(client_id)
            .filter(|offer| offer.generation == generation)
            .map(|offer| offer.grant)
            .unwrap_or_default();
        map.insert(client_id.to_string(), Offer { update_id, generation, paths, grant });
    }

    pub(super) fn resolve(
        &self,
        client_id: &str,
        update_id: &str,
        generation: u64,
    ) -> Option<(Vec<PathBuf>, std::sync::Weak<()>)> {
        let map = self.inner.lock().unwrap();
        let offer = map.get(client_id)?;
        (offer.update_id == update_id && offer.generation == generation)
            .then(|| (offer.paths.clone(), Arc::downgrade(&offer.grant)))
    }

    pub fn clear_client(&self, client_id: &str) {
        self.inner.lock().unwrap().remove(client_id);
    }

    pub fn clear_all(&self) {
        self.inner.lock().unwrap().clear();
    }
}

#[derive(Debug, Default)]
pub struct FileClipboardCoordinator {
    host_seq: u64,
    /// Pending local Host clipboard offers mapped by `update_id -> source paths`.
    local_offers: HashMap<String, Vec<PathBuf>>,
    /// Most recent remote offer announced by the connected client.
    remote_offer: Option<FileClipboardUpdate>,
    /// Echo suppression for paths we just materialized onto the local OS clipboard.
    pending_echo_paths: Option<Vec<PathBuf>>,
    last_broadcast_paths: Option<Vec<PathBuf>>,
}

impl FileClipboardCoordinator {
    pub fn current_seq(&self) -> u64 {
        self.host_seq
    }

    pub fn remote_offer(&self) -> Option<&FileClipboardUpdate> {
        self.remote_offer.as_ref()
    }

    /// Clears all offers and echo state on disconnect or permission withdrawal.
    pub fn clear(&mut self) {
        self.local_offers.clear();
        self.remote_offer = None;
        self.pending_echo_paths = None;
        self.last_broadcast_paths = None;
    }

    /// Suppresses the next local OS file-clipboard change matching `paths` (used after
    /// writing downloaded remote files onto the local clipboard).
    pub fn suppress_echo(&mut self, paths: Vec<PathBuf>) {
        self.pending_echo_paths = Some(paths);
    }

    /// Processes a remote `FileClipboardUpdate` from the authenticated client.
    pub fn handle_remote_update(
        &mut self,
        update: &FileClipboardUpdate,
        authorized: bool,
    ) -> FileClipboardAck {
        if !authorized {
            self.remote_offer = None;
            return FileClipboardAck {
                update_id: update.update_id.clone(),
                host_seq: self.host_seq,
                applied: false,
                reason: Some("file_clipboard_unauthorized".into()),
            };
        }
        if update.items.is_empty() || update.items.len() > FILE_CLIPBOARD_MAX_ITEMS {
            return FileClipboardAck {
                update_id: update.update_id.clone(),
                host_seq: self.host_seq,
                applied: false,
                reason: Some("invalid_file_clipboard_items".into()),
            };
        }
        self.host_seq += 1;
        let mut stored = update.clone();
        stored.host_seq = Some(self.host_seq);
        self.remote_offer = Some(stored);
        FileClipboardAck {
            update_id: update.update_id.clone(),
            host_seq: self.host_seq,
            applied: true,
            reason: None,
        }
    }

    /// False for the echo of a remote update and for repeated notifications,
    /// as for text. A copy that may not be shared is news all the same.
    pub(crate) fn is_news(&self, paths: &[PathBuf]) -> bool {
        self.pending_echo_paths.as_deref() != Some(paths)
            && self.last_broadcast_paths.as_deref() != Some(paths)
    }

    /// Something else replaced the last files, so copying them again counts.
    pub(crate) fn forget_last(&mut self) {
        self.last_broadcast_paths = None;
    }

    /// Processes a local OS file-clipboard change (e.g. Windows Explorer `CF_HDROP`).
    /// Never exposes raw local paths in the broadcast; maps them privately under `update_id`.
    pub fn handle_local_change(
        &mut self,
        host_id: &str,
        paths: Vec<PathBuf>,
        authorized: bool,
    ) -> Option<FileClipboardUpdate> {
        if let Some(expected) = self.pending_echo_paths.as_ref() {
            if expected == &paths {
                self.pending_echo_paths = None;
                return None;
            }
            self.pending_echo_paths = None;
        }
        if !authorized {
            return None;
        }
        if paths.is_empty() || paths.len() > FILE_CLIPBOARD_MAX_ITEMS {
            return None;
        }
        if self.last_broadcast_paths.as_ref() == Some(&paths) {
            return None;
        }

        let mut items = Vec::new();
        let mut safe_paths = Vec::new();
        let mut total_bytes = 0u64;
        for path in paths {
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            // Never expose symlinks via clipboard sync.
            if super::path_safety::is_link(&meta) {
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

        self.host_seq += 1;
        let update_id = Uuid::new_v4().to_string();
        // Retain only the latest local offer so memory stays bounded.
        self.local_offers.clear();
        self.local_offers
            .insert(update_id.clone(), safe_paths.clone());
        self.last_broadcast_paths = Some(safe_paths);

        Some(FileClipboardUpdate {
            update_id,
            source_device_id: host_id.to_string(),
            host_seq: Some(self.host_seq),
            items,
            total_bytes,
        })
    }

    /// Resolves source paths for an authorized `FileClipboardFetch`.
    pub fn resolve_local_offer(&self, update_id: &str, authorized: bool) -> Option<Vec<PathBuf>> {
        if !authorized {
            return None;
        }
        self.local_offers.get(update_id).cloned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unauthorized_sessions_never_receive_or_fetch_file_clipboard() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("notes.txt");
        fs::write(&file, b"hello").unwrap();

        let mut coord = FileClipboardCoordinator::default();
        assert!(coord
            .handle_local_change("host-1", vec![file.clone()], false)
            .is_none());

        let update = coord
            .handle_local_change("host-1", vec![file.clone()], true)
            .unwrap();
        assert_eq!(update.items.len(), 1);
        assert_eq!(update.items[0].name, "notes.txt");
        assert!(coord
            .resolve_local_offer(&update.update_id, false)
            .is_none());
        assert_eq!(
            coord.resolve_local_offer(&update.update_id, true),
            Some(vec![file])
        );

        // Revoking clears offers immediately.
        coord.clear();
        assert!(coord.resolve_local_offer(&update.update_id, true).is_none());
    }
}
