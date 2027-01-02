//! Per-host remote application favorites persisted in a sidecar JSON file
//! (`~/.deskpane/remote_app_favorites.json`) so `client_hosts.json` stays 100%
//! schema-compatible with Swift `DeskPaneCore`.
//!
//! Stores each favorite as `{ app_id, name }` in insertion order while still
//! deserializing legacy string-only arrays (`["app:notepad"]`).

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use deskpane_protocol::RemoteAppEntry;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FavoriteApp {
    pub app_id: String,
    #[serde(default)]
    pub name: String,
}

impl FavoriteApp {
    pub fn display_name(&self) -> &str {
        if !self.name.trim().is_empty() {
            &self.name
        } else {
            &self.app_id
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
enum StoredFavoriteEntry {
    Named(FavoriteApp),
    LegacyId(String),
}

impl From<StoredFavoriteEntry> for FavoriteApp {
    fn from(entry: StoredFavoriteEntry) -> Self {
        match entry {
            StoredFavoriteEntry::Named(app) => app,
            StoredFavoriteEntry::LegacyId(app_id) => FavoriteApp {
                app_id,
                name: String::new(),
            },
        }
    }
}

#[derive(Debug, Default, Clone, Serialize)]
struct StoredFavorites {
    hosts: BTreeMap<String, Vec<FavoriteApp>>,
}

#[derive(Debug, Default, Deserialize)]
struct LoadedFavorites {
    #[serde(default)]
    hosts: BTreeMap<String, Vec<StoredFavoriteEntry>>,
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
            .and_then(|bytes| serde_json::from_slice::<LoadedFavorites>(&bytes).ok())
            .map(|raw| {
                let mut hosts = BTreeMap::new();
                for (host_id, entries) in raw.hosts {
                    let mut seen = HashSet::new();
                    let mut deduped = Vec::new();
                    for item in entries.into_iter().map(FavoriteApp::from) {
                        if !item.app_id.is_empty() && seen.insert(item.app_id.clone()) {
                            deduped.push(item);
                        }
                    }
                    if !deduped.is_empty() {
                        hosts.insert(host_id, deduped);
                    }
                }
                StoredFavorites { hosts }
            })
            .unwrap_or_default();
        Self {
            path,
            data: Mutex::new(loaded),
        }
    }

    /// Returns persisted favorites for `host_id` in insertion order.
    pub fn favorites_entries(&self, host_id: &str) -> Vec<FavoriteApp> {
        self.data
            .lock()
            .hosts
            .get(host_id)
            .cloned()
            .unwrap_or_default()
    }

    pub fn favorites_for(&self, host_id: &str) -> Vec<String> {
        self.favorites_entries(host_id)
            .into_iter()
            .map(|entry| entry.app_id)
            .collect()
    }

    pub fn is_favorite(&self, host_id: &str, app_id: &str) -> bool {
        self.data
            .lock()
            .hosts
            .get(host_id)
            .is_some_and(|list| list.iter().any(|entry| entry.app_id == app_id))
    }

    pub fn toggle_favorite(&self, host_id: &str, app_id: &str) -> bool {
        self.toggle_favorite_named(host_id, app_id, "")
    }

    pub fn toggle_favorite_named(&self, host_id: &str, app_id: &str, name: &str) -> bool {
        let mut guard = self.data.lock();
        let entry = guard.hosts.entry(host_id.to_string()).or_default();
        let now_favorite = if let Some(pos) = entry.iter().position(|e| e.app_id == app_id) {
            entry.remove(pos);
            false
        } else {
            entry.push(FavoriteApp {
                app_id: app_id.to_string(),
                name: name.to_string(),
            });
            true
        };
        if entry.is_empty() {
            guard.hosts.remove(host_id);
        }
        let snapshot = guard.clone();
        drop(guard);
        let _ = save_atomic(&self.path, &snapshot);
        now_favorite
    }

    /// Updates saved display names from a fresh Host catalog without ever
    /// deleting favorites that are temporarily missing or uninstalled.
    pub fn sync_catalog_names(&self, host_id: &str, apps: &[RemoteAppEntry]) {
        let mut guard = self.data.lock();
        let Some(entries) = guard.hosts.get_mut(host_id) else {
            return;
        };
        let mut changed = false;
        for fav in entries.iter_mut() {
            if let Some(app) = apps.iter().find(|a| a.app_id == fav.app_id)
                && !app.name.trim().is_empty()
                && fav.name != app.name
            {
                fav.name = app.name.clone();
                changed = true;
            }
        }
        if changed {
            let snapshot = guard.clone();
            drop(guard);
            let _ = save_atomic(&self.path, &snapshot);
        }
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
    fn favorites_store_persists_per_host_independently_with_names_and_order() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("favorites.json");
        let store = RemoteAppFavoritesStore::new(path.clone());
        assert!(store.toggle_favorite_named("host-1", "app:notepad", "Notepad"));
        assert!(store.toggle_favorite_named("host-1", "app:calc", "Calculator"));
        assert!(store.toggle_favorite_named("host-2", "app:editor", "Code Editor"));
        assert!(store.is_favorite("host-1", "app:notepad"));
        assert_eq!(
            store.favorites_entries("host-1"),
            vec![
                FavoriteApp {
                    app_id: "app:notepad".into(),
                    name: "Notepad".into()
                },
                FavoriteApp {
                    app_id: "app:calc".into(),
                    name: "Calculator".into()
                },
            ]
        );
        assert!(!store.toggle_favorite_named("host-1", "app:notepad", "Notepad"));
        assert!(!store.is_favorite("host-1", "app:notepad"));

        let reloaded = RemoteAppFavoritesStore::new(path.clone());
        assert_eq!(
            reloaded.favorites_entries("host-1"),
            vec![FavoriteApp {
                app_id: "app:calc".into(),
                name: "Calculator".into()
            }]
        );
        assert_eq!(
            reloaded.favorites_entries("host-2"),
            vec![FavoriteApp {
                app_id: "app:editor".into(),
                name: "Code Editor".into()
            }]
        );

        // Unpairing host-1 removes only host-1 favorites and persists.
        reloaded.remove_host("host-1");
        let after_unpair = RemoteAppFavoritesStore::new(path);
        assert!(after_unpair.favorites_entries("host-1").is_empty());
        assert_eq!(after_unpair.favorites_for("host-2"), vec!["app:editor"]);
    }

    #[test]
    fn legacy_string_only_favorites_migrate_and_sync_names_without_pruning() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("favorites.json");
        fs::write(
            &path,
            r#"{"hosts":{"host-1":["app:notepad","app:removed","app:notepad"]}}"#,
        )
        .unwrap();

        let store = RemoteAppFavoritesStore::new(path.clone());
        assert_eq!(
            store.favorites_for("host-1"),
            vec!["app:notepad", "app:removed"]
        );
        store.sync_catalog_names(
            "host-1",
            &[RemoteAppEntry {
                app_id: "app:notepad".into(),
                name: "Notepad".into(),
                publisher: None,
                category: None,
                launchable: true,
            }],
        );
        // `app:removed` is NOT deleted; `app:notepad` gained its human name.
        let reloaded = RemoteAppFavoritesStore::new(path);
        assert_eq!(
            reloaded.favorites_entries("host-1"),
            vec![
                FavoriteApp {
                    app_id: "app:notepad".into(),
                    name: "Notepad".into()
                },
                FavoriteApp {
                    app_id: "app:removed".into(),
                    name: String::new()
                },
            ]
        );
    }
}
