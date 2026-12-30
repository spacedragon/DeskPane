//! Registry of active remote single-application and catalog sessions plus
//! unified exclusive graphical input control coordination across desktop and
//! single-application sessions (ADR-0001).

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use deskpane_protocol::{REMOTE_APP_MAX_STREAM_ID, REMOTE_APP_MIN_STREAM_ID};
use tokio::sync::{oneshot, watch};

/// Notification delivered to a live remote-app session when graphical input
/// control changes (e.g. another client took over or a desktop session changed ownership).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ControlGrant {
    pub read_only: bool,
    pub generation: u64,
}

struct RegisteredCatalog {
    client_id: String,
    cancel_tx: Option<oneshot::Sender<()>>,
}

struct RegisteredRemoteApp {
    client_id: String,
    _window_id: String,
    stream_id: u16,
    grant_tx: watch::Sender<ControlGrant>,
    cancel_tx: Option<oneshot::Sender<()>>,
}

struct Inner {
    next_stream_id: u16,
    control_generation: u64,
    /// Client currently holding graphical input control across desktop and remote-app sessions.
    controller_client_id: Option<String>,
    /// Active full-desktop session `(desktop_session_id, client_id)`, if any.
    desktop_session: Option<(String, String)>,
    /// Notifies any active full-desktop session whenever `controller_client_id` changes.
    desktop_grant_tx: watch::Sender<(Option<String>, u64)>,
    apps: HashMap<String, RegisteredRemoteApp>,
    catalogs: HashMap<String, RegisteredCatalog>,
    used_stream_ids: HashSet<u16>,
}

impl Default for Inner {
    fn default() -> Self {
        let (desktop_grant_tx, _) = watch::channel((None, 0));
        Self {
            next_stream_id: 0,
            control_generation: 0,
            controller_client_id: None,
            desktop_session: None,
            desktop_grant_tx,
            apps: HashMap::new(),
            catalogs: HashMap::new(),
            used_stream_ids: HashSet::new(),
        }
    }
}

#[derive(Clone, Default)]
pub struct RemoteAppRegistry {
    inner: Arc<Mutex<Inner>>,
}

pub struct AppCatalogGuard {
    registry: RemoteAppRegistry,
    session_id: String,
}

impl Drop for AppCatalogGuard {
    fn drop(&mut self) {
        self.registry
            .inner
            .lock()
            .unwrap()
            .catalogs
            .remove(&self.session_id);
    }
}

pub struct RemoteAppSessionGuard {
    registry: RemoteAppRegistry,
    pub session_id: String,
    pub stream_id: u16,
}

impl Drop for RemoteAppSessionGuard {
    fn drop(&mut self) {
        self.registry.unregister_app(&self.session_id);
    }
}

impl RemoteAppRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn active_app_count(&self) -> usize {
        self.inner.lock().unwrap().apps.len()
    }

    fn publish_grants(inner: &mut Inner) {
        inner.control_generation = inner.control_generation.wrapping_add(1);
        let gen = inner.control_generation;
        let controller = inner.controller_client_id.clone();
        for session in inner.apps.values() {
            let read_only = controller.as_deref() != Some(session.client_id.as_str());
            let _ = session.grant_tx.send(ControlGrant {
                read_only,
                generation: gen,
            });
        }
        let _ = inner.desktop_grant_tx.send((controller, gen));
    }

    /// Registers an active full-desktop session with the shared graphical control arbiter.
    ///
    /// - If graphical control is free, the desktop session acquires it automatically.
    /// - If the previous desktop session (without remote-app sessions of its own) held control
    ///   and was replaced by this desktop session, control transfers cleanly to the new desktop.
    /// - If the same client already holds control via a remote-app session, they share it.
    /// - If another client holds control via a remote-app session, desktop does NOT steal it
    ///   and cannot inject input alongside the remote-app controller (ADR-0001).
    pub fn register_desktop(
        &self,
        desktop_session_id: &str,
        client_id: &str,
    ) -> watch::Receiver<(Option<String>, u64)> {
        let mut inner = self.inner.lock().unwrap();
        let prev_desktop_client = inner.desktop_session.as_ref().map(|(_, cid)| cid.clone());
        inner.desktop_session = Some((desktop_session_id.to_string(), client_id.to_string()));

        let replaced_desktop_only_holder = prev_desktop_client.as_deref().is_some_and(|prev| {
            inner.controller_client_id.as_deref() == Some(prev)
                && !inner.apps.values().any(|s| s.client_id == prev)
        });
        if inner.controller_client_id.is_none() || replaced_desktop_only_holder {
            inner.controller_client_id = Some(client_id.to_string());
            Self::publish_grants(&mut inner);
        }
        inner.desktop_grant_tx.subscribe()
    }

    /// Releases desktop session participation in the shared graphical control arbiter.
    /// If the client still has remote-app sessions online, it keeps control; otherwise
    /// control is released immediately without promoting read-only viewers (ADR-0001).
    pub fn unregister_desktop(&self, desktop_session_id: &str, client_id: &str) {
        let mut inner = self.inner.lock().unwrap();
        let matched = inner
            .desktop_session
            .as_ref()
            .is_some_and(|(sid, cid)| sid == desktop_session_id && cid == client_id);
        if !matched {
            return;
        }
        inner.desktop_session = None;
        if inner.controller_client_id.as_deref() == Some(client_id) {
            let has_app = inner.apps.values().any(|s| s.client_id == client_id);
            if !has_app {
                inner.controller_client_id = None;
                Self::publish_grants(&mut inner);
            }
        }
    }

    /// Returns true strictly if this active full-desktop session currently holds
    /// exclusive graphical input control. Prevents split control with any remote-app
    /// controller of another client (ADR-0001).
    pub fn desktop_accepts_input(&self, desktop_session_id: &str, client_id: &str) -> bool {
        let inner = self.inner.lock().unwrap();
        inner
            .desktop_session
            .as_ref()
            .is_some_and(|(sid, cid)| sid == desktop_session_id && cid == client_id)
            && inner.controller_client_id.as_deref() == Some(client_id)
    }

    /// Explicitly grants desktop control to `client_id` (demoting any remote-app sessions
    /// of other clients).
    pub fn desktop_takeover(&self, desktop_session_id: &str, client_id: &str) {
        let mut inner = self.inner.lock().unwrap();
        if inner
            .desktop_session
            .as_ref()
            .is_some_and(|(sid, cid)| sid == desktop_session_id && cid == client_id)
            && inner.controller_client_id.as_deref() != Some(client_id)
        {
            inner.controller_client_id = Some(client_id.to_string());
            Self::publish_grants(&mut inner);
        }
    }

    /// Synchronous generation-checked gate for single-application input injection.
    pub fn is_controller(&self, client_id: &str, expected_generation: u64) -> bool {
        let inner = self.inner.lock().unwrap();
        inner.control_generation == expected_generation
            && inner.controller_client_id.as_deref() == Some(client_id)
    }

    pub fn register_catalog(
        &self,
        session_id: String,
        client_id: String,
    ) -> (AppCatalogGuard, oneshot::Receiver<()>) {
        let (tx, rx) = oneshot::channel();
        self.inner.lock().unwrap().catalogs.insert(
            session_id.clone(),
            RegisteredCatalog {
                client_id,
                cancel_tx: Some(tx),
            },
        );
        (
            AppCatalogGuard {
                registry: self.clone(),
                session_id,
            },
            rx,
        )
    }

    /// Registers a new remote single-app session, allocates its unique `stream_id`,
    /// and atomically evaluates shared graphical input control per ADR-0001.
    pub fn register_app(
        &self,
        session_id: String,
        client_id: String,
        window_id: String,
        requested_stream_id: Option<u16>,
    ) -> Result<(RemoteAppSessionGuard, watch::Receiver<ControlGrant>, oneshot::Receiver<()>), String>
    {
        let mut inner = self.inner.lock().unwrap();
        let stream_id = allocate_stream_id(&mut inner, requested_stream_id)?;

        let read_only = match inner.controller_client_id.as_deref() {
            None => {
                inner.controller_client_id = Some(client_id.clone());
                inner.control_generation = inner.control_generation.wrapping_add(1);
                let _ = inner
                    .desktop_grant_tx
                    .send((inner.controller_client_id.clone(), inner.control_generation));
                false
            }
            Some(holder) if holder == client_id => false,
            Some(_) => true,
        };

        let gen = inner.control_generation;
        let (grant_tx, grant_rx) = watch::channel(ControlGrant {
            read_only,
            generation: gen,
        });
        let (cancel_tx, cancel_rx) = oneshot::channel();
        inner.used_stream_ids.insert(stream_id);
        inner.apps.insert(
            session_id.clone(),
            RegisteredRemoteApp {
                client_id,
                _window_id: window_id,
                stream_id,
                grant_tx,
                cancel_tx: Some(cancel_tx),
            },
        );
        Ok((
            RemoteAppSessionGuard {
                registry: self.clone(),
                session_id,
                stream_id,
            },
            grant_rx,
            cancel_rx,
        ))
    }

    /// Explicit manual takeover (ADR-0001): transfers graphical input control to `client_id`.
    /// All remote-app sessions AND any active desktop session of the former holder are
    /// immediately notified and demoted to read-only.
    pub fn takeover(&self, client_id: &str) -> Option<u64> {
        let mut inner = self.inner.lock().unwrap();
        if !inner.apps.values().any(|s| s.client_id == client_id) {
            return None;
        }
        inner.controller_client_id = Some(client_id.to_string());
        Self::publish_grants(&mut inner);
        Some(inner.control_generation)
    }

    pub fn controller_client_id(&self) -> Option<String> {
        self.inner.lock().unwrap().controller_client_id.clone()
    }

    pub fn control_generation(&self) -> u64 {
        self.inner.lock().unwrap().control_generation
    }

    fn unregister_app(&self, session_id: &str) {
        let mut inner = self.inner.lock().unwrap();
        let Some(removed) = inner.apps.remove(session_id) else {
            return;
        };
        inner.used_stream_ids.remove(&removed.stream_id);

        // ADR-0001: Release control immediately when the holder's LAST graphical session
        // (desktop or remote-app) closes. Remaining read-only viewers stay read-only.
        if inner.controller_client_id.as_deref() == Some(removed.client_id.as_str()) {
            let still_has_app = inner
                .apps
                .values()
                .any(|s| s.client_id == removed.client_id);
            let still_has_desktop = inner
                .desktop_session
                .as_ref()
                .is_some_and(|(_, cid)| cid == removed.client_id.as_str());
            if !still_has_app && !still_has_desktop {
                inner.controller_client_id = None;
                Self::publish_grants(&mut inner);
            }
        }
    }

    pub fn close_client(&self, client_id: &str) -> usize {
        let mut inner = self.inner.lock().unwrap();
        let mut closed = 0;
        inner.catalogs.retain(|_, c| {
            if c.client_id == client_id {
                if let Some(tx) = c.cancel_tx.take() {
                    let _ = tx.send(());
                }
                closed += 1;
                false
            } else {
                true
            }
        });
        let mut freed_streams = Vec::new();
        inner.apps.retain(|_, s| {
            if s.client_id == client_id {
                if let Some(tx) = s.cancel_tx.take() {
                    let _ = tx.send(());
                }
                freed_streams.push(s.stream_id);
                closed += 1;
                false
            } else {
                true
            }
        });
        for sid in freed_streams {
            inner.used_stream_ids.remove(&sid);
        }
        if inner.controller_client_id.as_deref() == Some(client_id)
            && !inner
                .desktop_session
                .as_ref()
                .is_some_and(|(_, cid)| cid == client_id)
        {
            inner.controller_client_id = None;
            Self::publish_grants(&mut inner);
        }
        closed
    }

    pub fn close_all(&self) -> usize {
        let mut inner = self.inner.lock().unwrap();
        let mut closed = 0;
        for (_, mut c) in inner.catalogs.drain() {
            if let Some(tx) = c.cancel_tx.take() {
                let _ = tx.send(());
            }
            closed += 1;
        }
        for (_, mut s) in inner.apps.drain() {
            if let Some(tx) = s.cancel_tx.take() {
                let _ = tx.send(());
            }
            closed += 1;
        }
        inner.used_stream_ids.clear();
        if inner.desktop_session.is_none() {
            inner.controller_client_id = None;
        }
        Self::publish_grants(&mut inner);
        closed
    }
}

fn allocate_stream_id(inner: &mut Inner, requested: Option<u16>) -> Result<u16, String> {
    if let Some(id) = requested {
        if (REMOTE_APP_MIN_STREAM_ID..=REMOTE_APP_MAX_STREAM_ID).contains(&id)
            && !inner.used_stream_ids.contains(&id)
        {
            return Ok(id);
        }
    }
    let span = usize::from(REMOTE_APP_MAX_STREAM_ID - REMOTE_APP_MIN_STREAM_ID + 1);
    for _ in 0..span {
        let next = if inner.next_stream_id < REMOTE_APP_MIN_STREAM_ID
            || inner.next_stream_id >= REMOTE_APP_MAX_STREAM_ID
        {
            REMOTE_APP_MIN_STREAM_ID
        } else {
            inner.next_stream_id + 1
        };
        inner.next_stream_id = next;
        if !inner.used_stream_ids.contains(&next) {
            return Ok(next);
        }
    }
    Err("no free stream_id available for remote application session".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adr0001_shared_control_across_desktop_and_apps_with_generations() {
        let reg = RemoteAppRegistry::new();

        // Client A opens desktop + app -> both share control.
        let mut desktop_rx = reg.register_desktop("desk-1", "client-a");
        assert!(reg.desktop_accepts_input("desk-1", "client-a"));
        let (g_a1, rx_a1, _c1) = reg
            .register_app("s-a1".into(), "client-a".into(), "win:1".into(), Some(10))
            .unwrap();
        let gen_a = rx_a1.borrow().generation;
        assert!(!rx_a1.borrow().read_only);
        assert!(reg.is_controller("client-a", gen_a));

        // Client B opens app while A controls -> B starts read-only.
        let (g_b1, rx_b1, _cb1) = reg
            .register_app("s-b1".into(), "client-b".into(), "win:2".into(), None)
            .unwrap();
        assert!(rx_b1.borrow().read_only);

        // Closing A's desktop keeps A's control because A's app session is still online.
        reg.unregister_desktop("desk-1", "client-a");
        assert_eq!(reg.controller_client_id().as_deref(), Some("client-a"));

        // Re-open A's desktop, then B explicitly takes over -> A's desktop & app both lose control!
        let _desktop_rx2 = reg.register_desktop("desk-2", "client-a");
        assert!(reg.desktop_accepts_input("desk-2", "client-a"));
        let gen_b = reg.takeover("client-b").unwrap();
        assert_ne!(gen_b, gen_a);
        assert!(!reg.is_controller("client-a", gen_a));
        assert!(reg.is_controller("client-b", gen_b));
        assert!(rx_a1.borrow().read_only);
        assert!(!rx_b1.borrow().read_only);
        assert!(!reg.desktop_accepts_input("desk-2", "client-a"));
        assert_eq!(desktop_rx.borrow_and_update().0.as_deref(), Some("client-b"));

        // Even if Desktop B connects while App A (or B) controls, there is NEVER split control:
        let _desk_c = reg.register_desktop("desk-3", "client-c");
        assert!(
            !reg.desktop_accepts_input("desk-3", "client-c"),
            "new desktop must not split control with existing remote-app controller"
        );
        assert!(reg.is_controller("client-b", gen_b));

        // Disconnecting A's sessions does NOT release B's control.
        reg.unregister_desktop("desk-2", "client-a");
        drop(g_a1);
        assert_eq!(reg.controller_client_id().as_deref(), Some("client-b"));

        // Closing B's last graphical session releases control immediately without auto-promoting C!
        drop(g_b1);
        assert_eq!(reg.controller_client_id(), None);
        assert!(!reg.desktop_accepts_input("desk-3", "client-c"));
        reg.unregister_desktop("desk-3", "client-c");
    }
}
