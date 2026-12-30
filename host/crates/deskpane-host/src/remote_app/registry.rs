//! Registry of active remote single-application and catalog sessions plus
//! exclusive graphical input control coordination across concurrent sessions (ADR-0001).

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use deskpane_protocol::{REMOTE_APP_MAX_STREAM_ID, REMOTE_APP_MIN_STREAM_ID};
use tokio::sync::{oneshot, watch};

/// Notification delivered to a live remote-app session when graphical input
/// control changes (e.g. another client explicitly took over).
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

#[derive(Default)]
struct Inner {
    next_stream_id: u16,
    control_generation: u64,
    /// Client currently holding graphical input control across remote-app sessions.
    controller_client_id: Option<String>,
    /// Sessions currently active.
    apps: HashMap<String, RegisteredRemoteApp>,
    catalogs: HashMap<String, RegisteredCatalog>,
    used_stream_ids: HashSet<u16>,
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
    /// and determines initial graphical input control per ADR-0001:
    /// - If `desktop_holder` is `Some(other)` (another client holds the full-desktop session)
    ///   or another client holds remote-app control -> starts `read_only = true`.
    /// - Otherwise, if free or already held by the same `client_id` -> `read_only = false`.
    pub fn register_app(
        &self,
        session_id: String,
        client_id: String,
        window_id: String,
        requested_stream_id: Option<u16>,
        desktop_holder: Option<&str>,
    ) -> Result<(RemoteAppSessionGuard, watch::Receiver<ControlGrant>, oneshot::Receiver<()>), String>
    {
        let mut inner = self.inner.lock().unwrap();
        let stream_id = allocate_stream_id(&mut inner, requested_stream_id)?;

        // Reconcile current graphical controller with any active desktop session holder.
        let external_holder = desktop_holder.filter(|h| *h != client_id.as_str());
        let read_only = if external_holder.is_some() {
            true
        } else {
            match inner.controller_client_id.as_deref() {
                None => {
                    inner.controller_client_id = Some(client_id.clone());
                    false
                }
                Some(holder) if holder == client_id => false,
                Some(_) => true,
            }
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
    /// All sessions of the previous holder immediately become `read_only = true`.
    pub fn takeover(&self, client_id: &str) -> bool {
        let mut inner = self.inner.lock().unwrap();
        if !inner.apps.values().any(|s| s.client_id == client_id) {
            return false;
        }
        inner.control_generation = inner.control_generation.wrapping_add(1);
        let gen = inner.control_generation;
        inner.controller_client_id = Some(client_id.to_string());
        for session in inner.apps.values() {
            let read_only = session.client_id != client_id;
            let _ = session.grant_tx.send(ControlGrant {
                read_only,
                generation: gen,
            });
        }
        true
    }

    pub fn controller_client_id(&self) -> Option<String> {
        self.inner.lock().unwrap().controller_client_id.clone()
    }

    fn unregister_app(&self, session_id: &str) {
        let mut inner = self.inner.lock().unwrap();
        let Some(removed) = inner.apps.remove(session_id) else {
            return;
        };
        inner.used_stream_ids.remove(&removed.stream_id);

        // ADR-0001: Release control immediately when the holder's LAST graphical session closes.
        // Remaining read-only viewers stay read-only until explicit takeover.
        if inner.controller_client_id.as_deref() == Some(removed.client_id.as_str()) {
            let still_has_session = inner
                .apps
                .values()
                .any(|s| s.client_id == removed.client_id);
            if !still_has_session {
                inner.controller_client_id = None;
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
        if inner.controller_client_id.as_deref() == Some(client_id) {
            inner.controller_client_id = None;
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
        inner.controller_client_id = None;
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
    fn adr0001_shared_control_per_client_and_manual_takeover() {
        let reg = RemoteAppRegistry::new();

        // Client A opens two independent app windows -> both share control, unique stream IDs.
        let (g_a1, rx_a1, _c1) = reg
            .register_app("s-a1".into(), "client-a".into(), "win:1".into(), Some(10), None)
            .unwrap();
        let (g_a2, rx_a2, _c2) = reg
            .register_app("s-a2".into(), "client-a".into(), "win:2".into(), Some(10), None)
            .unwrap();
        assert_eq!(g_a1.stream_id, 10);
        assert_ne!(g_a2.stream_id, 10);
        assert!(!rx_a1.borrow().read_only);
        assert!(!rx_a2.borrow().read_only);

        // Client B enters while A controls -> B starts read-only.
        let (g_b1, rx_b1, _cb1) = reg
            .register_app("s-b1".into(), "client-b".into(), "win:3".into(), None, None)
            .unwrap();
        assert!(rx_b1.borrow().read_only);

        // Closing one of A's windows keeps A's control on the other window.
        drop(g_a1);
        assert_eq!(reg.controller_client_id().as_deref(), Some("client-a"));

        // Explicit manual takeover transfers control to B and turns A read-only.
        assert!(reg.takeover("client-b"));
        assert!(rx_a2.borrow().read_only);
        assert!(!rx_b1.borrow().read_only);

        // Late disconnect of A's remaining session does NOT release B's control.
        drop(g_a2);
        assert_eq!(reg.controller_client_id().as_deref(), Some("client-b"));

        // Closing B's last graphical session releases control immediately.
        drop(g_b1);
        assert_eq!(reg.controller_client_id(), None);
    }
}
