//! Per-host remote application favorites persisted in a sidecar JSON file
//! (`~/.deskpane/remote_app_favorites.json`) so `client_hosts.json` stays 100%
//! schema-compatible with Swift `DeskPaneCore`.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
struct StoredFavorites {
    #[serde(default)]
    hosts: BTreeMap<String, Vec<String>>,
}

pub struct RemoteAppFavoritesStore {
    path: PathBuf,
    data: Mutex<StoredFavorites>,
}

impl RemoteAppFavoritesStore {
    pub fn open_default() -> Self {
        Self::new(crate::platform::profile_dir().join("remote_app_favorites.json"))
    }

    pub fn new(path: PathBuf) -> Self {
        let loaded = fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<StoredFavorites>(&bytes).ok())
            .unwrap_or_default();
        Self {
            path,
            data: Mutex::new(loaded),
        }
    }

    pub fn favorites_for(&self, host_id: &str) -> Vec<String> {
        self.data
            .lock()
            .hosts
            .get(host_id)
            .cloned()
            .unwrap_or_default()
    }

    pub fn is_favorite(&self, host_id: &str, app_id: &str) -> bool {
        self.data
            .lock()
            .hosts
            .get(host_id)
            .is_some_and(|list| list.iter().any(|id| id == app_id))
    }

    pub fn toggle_favorite(&self, host_id: &str, app_id: &str) -> bool {
        let mut guard = self.data.lock();
        let entry = guard.hosts.entry(host_id.to_string()).or_default();
        let now_favorite = if let Some(pos) = entry.iter().position(|id| id == app_id) {
            entry.remove(pos);
            false
        } else {
            entry.push(app_id.to_string());
            true
        };
        let snapshot = guard.clone();
        drop(guard);
        let _ = save_atomic(&self.path, &snapshot);
        now_favorite
    }

    pub fn remove_host(&self, host_id: &str) {
        let mut guard = self.data.lock();
        if guard.hosts.remove(host_id).is_some() {
            let snapshot = guard.clone();
            drop(guard);
            let _ = save_atomic(&self.path, &snapshot);
        }
    }

    pub fn favorite_set(&self, host_id: &str) -> HashSet<String> {
        self.favorites_for(host_id).into_iter().collect()
    }
}

fn save_atomic(path: &Path, data: &StoredFavorites) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("json.tmp");
    let bytes = serde_json::to_vec_pretty(data).map_err(std::io::Error::other)?;
    fs::write(&tmp, bytes)?;
    fs::rename(&tmp, path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn favorites_store_persists_per_host_independently() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("favorites.json");
        let store = RemoteAppFavoritesStore::new(path.clone());
        assert!(store.toggle_favorite("host-1", "app:notepad"));
        assert!(store.toggle_favorite("host-1", "app:calc"));
        assert!(store.toggle_favorite("host-2", "app:editor"));
        assert!(store.is_favorite("host-1", "app:notepad"));
        assert!(!store.toggle_favorite("host-1", "app:notepad"));
        assert!(!store.is_favorite("host-1", "app:notepad"));

        let reloaded = RemoteAppFavoritesStore::new(path);
        assert_eq!(reloaded.favorites_for("host-1"), vec!["app:calc"]);
        assert_eq!(reloaded.favorites_for("host-2"), vec!["app:editor"]);
    }
}
