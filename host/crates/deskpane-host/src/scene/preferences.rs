use super::Snapshot;
use crate::config::{sha256_hex, HostStore};
use deskpane_protocol::{AppScene, Scene};
use std::{
    collections::BTreeMap,
    io::{self, Write},
    path::PathBuf,
};

/// Host-local, separate from pairing records. The session owns the only
/// writer. Rotating the token also fences clicks delayed across Alt-Tab.
#[derive(Clone)]
pub(crate) struct Preferences {
    path: PathBuf,
    owner: String,
    entries: BTreeMap<String, Scene>,
    active: u64,
    state: AppScene,
}

impl Preferences {
    pub fn load(store: &HostStore, client: &str) -> io::Result<Self> {
        let path = store.scene_path();
        let entries = match std::fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes)?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => BTreeMap::new(),
            Err(e) => return Err(e),
        };
        Ok(Self {
            path,
            owner: client.to_owned(),
            entries,
            active: 0,
            state: AppScene::default(),
        })
    }

    fn key(&self) -> String {
        sha256_hex(format!("deskpane-app-v1/{}/{:016x}", self.owner, self.active).as_bytes())
    }

    pub fn focus(&mut self, s: Snapshot) -> AppScene {
        if self.active != s.app {
            self.active = s.app;
            self.state = if s.app == 0 {
                AppScene::default()
            } else {
                AppScene {
                    token: rand::random::<u64>().max(1),
                    mode: self.entries.get(&self.key()).copied(),
                }
            };
        }
        self.state
    }

    /// Focus may have changed during the write. Keep the current token.
    pub fn adopt(&mut self, saved: Self) {
        self.entries = saved.entries;
        if self.active != 0 {
            self.state.mode = self.entries.get(&self.key()).copied();
        }
    }

    pub fn update(&mut self, request: AppScene, s: Snapshot) -> io::Result<()> {
        let current = self.focus(s);
        if current.token == 0 || request.token != current.token {
            return Err(io::Error::other("foreground changed"));
        }
        if current.mode == request.mode {
            return Ok(());
        }
        let mut next = self.entries.clone();
        if let Some(mode) = request.mode {
            next.insert(self.key(), mode);
        } else {
            next.remove(&self.key());
        }
        let mut tmp = tempfile::NamedTempFile::new_in(self.path.parent().unwrap())?;
        tmp.write_all(&serde_json::to_vec(&next)?)?;
        tmp.as_file().sync_all()?;
        tmp.persist(&self.path).map_err(|e| e.error)?;
        self.entries = next;
        self.state = request;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn explicit_save_reopen_forget_and_stale_click() {
        let dir = tempfile::tempdir().unwrap();
        let store = HostStore::new(dir.path()).unwrap();
        let app = || Snapshot {
            app: super::super::app_key("private/player.exe", "private-id"),
            ..Default::default()
        };
        let other = Snapshot {
            app: 2,
            ..Default::default()
        };
        let reopen = || Preferences::load(&store, "paired-client").unwrap();
        let mut p = reopen();
        let mut req = p.focus(app());
        assert!(req.mode.is_none());
        req.mode = Some(Scene::Media);
        assert!(p.update(req, other).is_err());
        assert!(p.update(req, app()).is_err());
        req.token = p.focus(app()).token;
        p.update(req, app()).unwrap();
        assert!(p.focus(other).mode.is_none());
        drop(p);
        let json = std::fs::read_to_string(store.scene_path()).unwrap();
        assert!(!json.contains("private") && !json.contains("paired-client"));
        let mut p = reopen();
        assert_eq!(p.focus(app()).mode, Some(Scene::Media));
        assert!(Preferences::load(&store, "second")
            .unwrap()
            .focus(app())
            .mode
            .is_none());
        assert!(p.update(req, app()).is_err());
        let mut clear = p.focus(app());
        clear.mode = None;
        p.update(clear, app()).unwrap();
        assert!(reopen().focus(app()).mode.is_none());
    }
}
