//! Registry of active remote single-application and catalog sessions plus
//! unified exclusive graphical input control coordination across desktop and
//! single-application sessions (ADR-0001).
//!
//! Ownership transitions serialize through `handoff_mu`, synchronously invoke
//! the outgoing holder's revoke hook (releasing held keys/buttons and fencing
//! any partial in-flight input frame) BEFORE granting control to the new
//! controller, and advance a monotonic `control_generation` validated by both
//! desktop and remote-app sessions.

use std::collections::{HashMap, HashSet};
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

use deskpane_protocol::{REMOTE_APP_MAX_STREAM_ID, REMOTE_APP_MIN_STREAM_ID};
use tokio::io::{AsyncRead, ReadBuf};
use tokio::sync::{oneshot, watch};

fn next_generation(current: u64) -> u64 {
    let next = current.wrapping_add(1);
    if next == 0 {
        1
    } else {
        next
    }
}

/// Outcome of an atomically serialized control-gated input dispatch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControlDispatch<T> {
    /// Ownership and `expected_generation` matched under `handoff_mu`, and the
    /// input closure executed strictly serialized against release and transfer.
    Executed(T),
    /// This client currently holds control (or another transition occurred),
    /// but the message's read-start generation predates the current epoch.
    StaleGeneration,
    /// This session does not currently hold graphical input control.
    NotController,
}

/// `AsyncRead` adapter that binds every framed wire message to the exact
/// `RemoteAppRegistry::control_generation()` active when its first byte starts
/// arriving. `read_started_gen == 0` marks an idle reader between frames.
pub struct GenerationBoundReader<R> {
    inner: R,
    registry: RemoteAppRegistry,
    read_started_gen: Arc<AtomicU64>,
}

impl<R> GenerationBoundReader<R> {
    pub fn new(inner: R, registry: RemoteAppRegistry, read_started_gen: Arc<AtomicU64>) -> Self {
        Self {
            inner,
            registry,
            read_started_gen,
        }
    }
}

impl<R: AsyncRead + Unpin> AsyncRead for GenerationBoundReader<R> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let pre_gen = if self.read_started_gen.load(Ordering::Acquire) == 0 {
            self.registry.control_generation()
        } else {
            0
        };
        let before = buf.filled().len();
        let result = Pin::new(&mut self.inner).poll_read(cx, buf);
        if buf.filled().len() > before && pre_gen != 0 {
            let _ = self.read_started_gen.compare_exchange(
                0,
                pre_gen,
                Ordering::AcqRel,
                Ordering::Acquire,
            );
        }
        result
    }
}

/// Synchronous callback invoked BEFORE graphical control is granted to a new
/// controller: releases any held keys/buttons on the outgoing session and marks
/// any partially read in-flight frame stale.
/// Return false until every release has succeeded. The registry retains
/// failed hooks even after their session has been removed.
pub type ControlRevokeHook = Arc<dyn Fn() -> bool + Send + Sync>;

fn noop_revoke_hook() -> ControlRevokeHook {
    Arc::new(|| true)
}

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

struct RegisteredDesktop {
    session_id: String,
    client_id: String,
    on_revoke: ControlRevokeHook,
}

struct RegisteredRemoteApp {
    client_id: String,
    _window_id: String,
    stream_id: u16,
    grant_tx: watch::Sender<ControlGrant>,
    cancel_tx: Option<oneshot::Sender<()>>,
    on_revoke: ControlRevokeHook,
}

struct Inner {
    paused: bool,
    draining: bool,
    pending_releases: Vec<ControlRevokeHook>,
    next_stream_id: u16,
    control_generation: u64,
    /// Client currently holding graphical input control across desktop and remote-app sessions.
    controller_client_id: Option<String>,
    /// Active full-desktop session, if any.
    desktop_session: Option<RegisteredDesktop>,
    /// Notifies any active full-desktop session whenever `controller_client_id` or generation changes.
    desktop_grant_tx: watch::Sender<(Option<String>, u64)>,
    apps: HashMap<String, RegisteredRemoteApp>,
    catalogs: HashMap<String, RegisteredCatalog>,
    used_stream_ids: HashSet<u16>,
}

impl Default for Inner {
    fn default() -> Self {
        let (desktop_grant_tx, _) = watch::channel((None, 1));
        Self {
            paused: false,
            draining: false,
            pending_releases: Vec::new(),
            next_stream_id: 0,
            control_generation: 1,
            controller_client_id: None,
            desktop_session: None,
            desktop_grant_tx,
            apps: HashMap::new(),
            catalogs: HashMap::new(),
            used_stream_ids: HashSet::new(),
        }
    }
}

/// Maximum number of concurrent hung/in-flight blocking snapshot threads allowed
/// on the Host. Each blocking task owns one permit until it actually returns,
/// so a single hung window never blocks other windows and repeated refreshes can
/// never accumulate unbounded threads or bitmaps.
pub const REMOTE_APP_MAX_SNAPSHOT_WORKERS: usize = 2;

#[derive(Clone)]
pub struct RemoteAppRegistry {
    // An OS pointer callback can synchronously initiate a takeover. Never
    // hold inner or the input tracker while repositioning the pointer.
    handoff_mu: Arc<parking_lot::ReentrantMutex<()>>,
    inner: Arc<Mutex<Inner>>,
    /// Bounds concurrent remote-app static window snapshot batches to 1 at a time.
    snapshot_slot: Arc<tokio::sync::Semaphore>,
    /// Permits owned by individual blocking window-capture tasks so hung calls
    /// stay strictly bounded without starving healthy windows.
    snapshot_workers: Arc<tokio::sync::Semaphore>,
    /// Windows with an active blocking capture task. Registered when the
    /// `SnapshotWorkerGuard` is created (before spawning) and removed strictly
    /// on `Drop`, so a completion racing with a timeout can never leak a stale
    /// marker.
    in_flight_snapshot_windows: Arc<Mutex<HashSet<String>>>,
}

impl Default for RemoteAppRegistry {
    fn default() -> Self {
        Self {
            handoff_mu: Arc::new(parking_lot::ReentrantMutex::new(())),
            inner: Arc::new(Mutex::new(Inner::default())),
            snapshot_slot: Arc::new(tokio::sync::Semaphore::new(1)),
            snapshot_workers: Arc::new(tokio::sync::Semaphore::new(
                REMOTE_APP_MAX_SNAPSHOT_WORKERS,
            )),
            in_flight_snapshot_windows: Arc::new(Mutex::new(HashSet::new())),
        }
    }
}

/// Moved into each blocking window-capture task so both the worker permit and
/// the in-flight window registration are tied strictly to the task's lifetime.
pub struct SnapshotWorkerGuard {
    _permit: tokio::sync::OwnedSemaphorePermit,
    in_flight_windows: Arc<Mutex<HashSet<String>>>,
    window_id: String,
}

impl Drop for SnapshotWorkerGuard {
    fn drop(&mut self) {
        self.in_flight_windows.lock().unwrap().remove(&self.window_id);
    }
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

    pub fn snapshot_semaphore(&self) -> Arc<tokio::sync::Semaphore> {
        self.snapshot_slot.clone()
    }

    pub fn snapshot_worker_semaphore(&self) -> Arc<tokio::sync::Semaphore> {
        self.snapshot_workers.clone()
    }

    pub fn is_snapshot_window_in_flight(&self, window_id: &str) -> bool {
        self.in_flight_snapshot_windows
            .lock()
            .unwrap()
            .contains(window_id)
    }

    /// Atomically registers `window_id` as in-flight before the blocking task
    /// is spawned. Returns `None` (releasing `permit`) if a capture for that
    /// window is already running.
    pub fn try_begin_snapshot_worker(
        &self,
        permit: tokio::sync::OwnedSemaphorePermit,
        window_id: String,
    ) -> Option<SnapshotWorkerGuard> {
        let inserted = self
            .in_flight_snapshot_windows
            .lock()
            .unwrap()
            .insert(window_id.clone());
        if !inserted {
            drop(permit);
            return None;
        }
        Some(SnapshotWorkerGuard {
            _permit: permit,
            in_flight_windows: self.in_flight_snapshot_windows.clone(),
            window_id,
        })
    }

    fn publish_grants(inner: &mut Inner) {
        inner.control_generation = next_generation(inner.control_generation);
        let gen = inner.control_generation;
        let controller = inner.controller_client_id.clone();
        for session in inner.apps.values() {
            let read_only = controller.as_deref() != Some(session.client_id.as_str());
            let _ = session.grant_tx.send(ControlGrant {
                read_only,
                generation: gen,
            });
        }
        inner.desktop_grant_tx.send_replace((controller, gen));
    }

    fn collect_revoke_hooks(inner: &Inner, outgoing_client_id: &str) -> Vec<ControlRevokeHook> {
        let mut hooks = Vec::new();
        if let Some(desk) = &inner.desktop_session {
            if desk.client_id == outgoing_client_id {
                hooks.push(desk.on_revoke.clone());
            }
        }
        for app in inner.apps.values() {
            if app.client_id == outgoing_client_id {
                hooks.push(app.on_revoke.clone());
            }
        }
        hooks
    }

    // Caller holds handoff_mu. A backend can call back on the same thread
    // during a key-up. Such a callback must neither recursively run the hook
    // nor treat its temporary absence from pending_releases as success.
    fn drain(&self, hooks: impl IntoIterator<Item = ControlRevokeHook>) -> bool {
        let mut pending = {
            let mut inner = self.inner.lock().unwrap();
            inner.pending_releases.extend(hooks);
            if inner.draining {
                return false;
            }
            inner.draining = true;
            std::mem::take(&mut inner.pending_releases)
        };
        pending.retain(|hook| !hook());
        let mut inner = self.inner.lock().unwrap();
        inner.pending_releases.extend(pending);
        if inner.pending_releases.is_empty() {
            inner.draining = false;
            return true;
        }

        // A single connection can fail cleanup while sibling windows and
        // the desktop still hold other keys. A grant is client-wide, so a
        // failure that revokes it must also drain every remaining sibling.
        let mut siblings = inner
            .controller_client_id
            .as_deref()
            .map(|id| Self::collect_revoke_hooks(&inner, id))
            .unwrap_or_default();
        inner.controller_client_id = None;
        inner.control_generation = next_generation(inner.control_generation);
        drop(inner);
        siblings.retain(|hook| !hook());
        let mut inner = self.inner.lock().unwrap();
        inner.pending_releases.extend(siblings);
        inner.draining = false;
        Self::publish_grants(&mut inner);
        false
    }

    /// Registers an active full-desktop session without a custom revoke hook (for unit tests).
    pub fn register_desktop(
        &self,
        desktop_session_id: &str,
        client_id: &str,
    ) -> watch::Receiver<(Option<String>, u64)> {
        self.register_desktop_with_hook(desktop_session_id, client_id, noop_revoke_hook())
    }

    /// Registers an active full-desktop session with a synchronous revoke hook.
    ///
    /// - If graphical control is free, the desktop session acquires it automatically.
    /// - If the previous desktop session (without remote-app sessions of its own) held control
    ///   and was replaced by this desktop session, its revoke hook runs before transferring control.
    /// - If the same client already holds control via a remote-app session, they share it.
    /// - If another client holds control via a remote-app session, desktop starts read-only
    ///   (ADR-0001) and can reclaim in place via `desktop_takeover`.
    pub fn register_desktop_with_hook(
        &self,
        desktop_session_id: &str,
        client_id: &str,
        on_revoke: ControlRevokeHook,
    ) -> watch::Receiver<(Option<String>, u64)> {
        let _handoff = self.handoff_mu.lock();
        let previous = {
            let mut inner = self.inner.lock().unwrap();
            let previous = inner.desktop_session.take();
            if let Some(desk) = &previous {
                if inner.controller_client_id.as_ref() == Some(&desk.client_id)
                    && !inner.apps.values().any(|s| s.client_id == desk.client_id)
                {
                    inner.controller_client_id = None;
                    inner.control_generation = next_generation(inner.control_generation);
                }
            }
            previous
        };
        let drained = self.drain(previous.map(|d| d.on_revoke));
        let mut inner = self.inner.lock().unwrap();
        inner.desktop_session = Some(RegisteredDesktop {
            session_id: desktop_session_id.to_string(),
            client_id: client_id.to_string(),
            on_revoke,
        });
        // A paired desktop may connect while the Host is paused. Reserve
        // the vacant slot as usual, but every input gate still checks paused.
        if drained && inner.controller_client_id.is_none() {
            inner.controller_client_id = Some(client_id.to_string());
            Self::publish_grants(&mut inner);
        }
        inner.desktop_grant_tx.subscribe()
    }

    /// Releases desktop session participation in the shared graphical control arbiter.
    /// If the client still has remote-app sessions online, it keeps control; otherwise
    /// control is released immediately without promoting read-only viewers (ADR-0001).
    pub fn unregister_desktop(&self, desktop_session_id: &str, client_id: &str) {
        let _handoff = self.handoff_mu.lock();
        let mut inner = self.inner.lock().unwrap();
        let matched = inner
            .desktop_session
            .as_ref()
            .is_some_and(|d| d.session_id == desktop_session_id && d.client_id == client_id);
        if !matched {
            return;
        }
        let desk = inner.desktop_session.take().unwrap();
        drop(inner);
        self.drain([desk.on_revoke]);
        let mut inner = self.inner.lock().unwrap();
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
        !inner.paused
            && !inner.draining
            && inner
                .desktop_session
                .as_ref()
                .is_some_and(|d| d.session_id == desktop_session_id && d.client_id == client_id)
            && inner.controller_client_id.as_deref() == Some(client_id)
    }

    /// Synchronous generation-checked gate for full-desktop input injection.
    pub fn desktop_is_controller(
        &self,
        desktop_session_id: &str,
        client_id: &str,
        expected_generation: u64,
    ) -> bool {
        let inner = self.inner.lock().unwrap();
        !inner.paused
            && !inner.draining
            && inner.control_generation == expected_generation
            && inner
                .desktop_session
                .as_ref()
                .is_some_and(|d| d.session_id == desktop_session_id && d.client_id == client_id)
            && inner.controller_client_id.as_deref() == Some(client_id)
    }

    /// Explicit in-place takeover by an active full-desktop session.
    /// Synchronously releases the outgoing controller's held input BEFORE granting
    /// control to this desktop session and advancing `control_generation`.
    pub fn desktop_takeover(&self, desktop_session_id: &str, client_id: &str) -> Option<u64> {
        self.transfer(client_id, |inner| {
            inner
                .desktop_session
                .as_ref()
                .is_some_and(|d| d.session_id == desktop_session_id && d.client_id == client_id)
        })
    }

    /// Synchronous generation-checked gate for single-application input injection.
    pub fn is_controller(&self, client_id: &str, expected_generation: u64) -> bool {
        let inner = self.inner.lock().unwrap();
        !inner.paused
            && !inner.draining
            && expected_generation != 0
            && inner.control_generation == expected_generation
            && inner.controller_client_id.as_deref() == Some(client_id)
    }

    /// Runs `f` serialized under `handoff_mu` (used for releasing already-held
    /// keys/buttons so explicit releases never race with concurrent takeovers).
    pub fn with_handoff_lock<T>(&self, f: impl FnOnce() -> T) -> T {
        let _handoff = self.handoff_mu.lock();
        f()
    }

    /// Atomically validates single-application ownership + `expected_generation`
    /// and executes `f` while holding `handoff_mu`, strictly serializing final
    /// validation and input delivery with revoke-hook releases and transfers.
    pub fn with_app_control<T>(
        &self,
        client_id: &str,
        expected_generation: u64,
        f: impl FnOnce() -> T,
    ) -> ControlDispatch<T> {
        let _handoff = self.handoff_mu.lock();
        {
            let inner = self.inner.lock().unwrap();
            if inner.paused
                || inner.draining
                || inner.controller_client_id.as_deref() != Some(client_id)
            {
                return ControlDispatch::NotController;
            }
            if expected_generation == 0 || inner.control_generation != expected_generation {
                return ControlDispatch::StaleGeneration;
            }
        }
        ControlDispatch::Executed(f())
    }

    /// Atomically validates full-desktop ownership + `expected_generation` and
    /// executes `f` while holding `handoff_mu`, strictly serializing final
    /// validation and input delivery with revoke-hook releases and transfers.
    pub fn with_desktop_control<T>(
        &self,
        desktop_session_id: &str,
        client_id: &str,
        expected_generation: u64,
        f: impl FnOnce() -> T,
    ) -> ControlDispatch<T> {
        let _handoff = self.handoff_mu.lock();
        {
            let inner = self.inner.lock().unwrap();
            let desktop_matches = inner
                .desktop_session
                .as_ref()
                .is_some_and(|d| d.session_id == desktop_session_id && d.client_id == client_id);
            if inner.paused
                || inner.draining
                || !desktop_matches
                || inner.controller_client_id.as_deref() != Some(client_id)
            {
                return ControlDispatch::NotController;
            }
            if expected_generation == 0 || inner.control_generation != expected_generation {
                return ControlDispatch::StaleGeneration;
            }
        }
        ControlDispatch::Executed(f())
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

    /// Registers a new remote single-app session without a custom revoke hook (for unit tests).
    pub fn register_app(
        &self,
        session_id: String,
        client_id: String,
        window_id: String,
        requested_stream_id: Option<u16>,
    ) -> Result<
        (
            RemoteAppSessionGuard,
            watch::Receiver<ControlGrant>,
            oneshot::Receiver<()>,
        ),
        String,
    > {
        self.register_app_with_hook(
            session_id,
            client_id,
            window_id,
            requested_stream_id,
            noop_revoke_hook(),
        )
    }

    /// Registers a new remote single-app session with a synchronous revoke hook, allocates
    /// its unique `stream_id`, and atomically evaluates shared graphical input control (ADR-0001).
    pub fn register_app_with_hook(
        &self,
        session_id: String,
        client_id: String,
        window_id: String,
        requested_stream_id: Option<u16>,
        on_revoke: ControlRevokeHook,
    ) -> Result<
        (
            RemoteAppSessionGuard,
            watch::Receiver<ControlGrant>,
            oneshot::Receiver<()>,
        ),
        String,
    > {
        let _handoff = self.handoff_mu.lock();
        let drained = self.drain([]);
        let mut inner = self.inner.lock().unwrap();
        if inner.paused || inner.draining {
            return Err("input control unavailable".into());
        }
        let stream_id = allocate_stream_id(&mut inner, requested_stream_id)?;

        let read_only = match inner.controller_client_id.as_deref() {
            None if !drained => true,
            None => {
                inner.controller_client_id = Some(client_id.clone());
                Self::publish_grants(&mut inner);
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
                on_revoke,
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
    /// Synchronously invokes the outgoing controller's revoke hooks (releasing held keys/buttons
    /// and fencing any partial in-flight input frame) BEFORE granting control and notifying
    /// all remote-app sessions and any active desktop session.
    pub fn takeover(&self, client_id: &str) -> Option<u64> {
        self.transfer(client_id, |inner| {
            inner.apps.values().any(|s| s.client_id == client_id)
                || inner
                    .desktop_session
                    .as_ref()
                    .is_some_and(|d| d.client_id == client_id)
        })
    }

    fn transfer(&self, client_id: &str, registered: impl Fn(&Inner) -> bool) -> Option<u64> {
        let _handoff = self.handoff_mu.lock();
        let hooks_to_run = {
            let mut inner = self.inner.lock().unwrap();
            if inner.paused || inner.draining || !registered(&inner) {
                return None;
            }
            if inner.controller_client_id.as_deref() == Some(client_id) {
                return Some(inner.control_generation);
            }
            let hooks = inner
                .controller_client_id
                .clone()
                .map(|prev| Self::collect_revoke_hooks(&inner, &prev))
                .unwrap_or_default();
            // Revoke outgoing controller immediately before running release hooks.
            inner.controller_client_id = None;
            inner.control_generation = next_generation(inner.control_generation);
            hooks
        };

        if !self.drain(hooks_to_run) {
            return None;
        }

        let mut inner = self.inner.lock().unwrap();
        if inner.paused || !registered(&inner) {
            Self::publish_grants(&mut inner);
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
        let _handoff = self.handoff_mu.lock();
        let mut inner = self.inner.lock().unwrap();
        let Some(removed) = inner.apps.remove(session_id) else {
            return;
        };
        inner.used_stream_ids.remove(&removed.stream_id);
        drop(inner);
        self.drain([removed.on_revoke]);
        let mut inner = self.inner.lock().unwrap();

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
                .is_some_and(|d| d.client_id == removed.client_id.as_str());
            if !still_has_app && !still_has_desktop {
                inner.controller_client_id = None;
                Self::publish_grants(&mut inner);
            }
        }
    }

    pub fn close_client(&self, client_id: &str) -> usize {
        self.force_close(Some(client_id))
    }

    /// Reserve the existing desktop holder but fence every input path while
    /// the policy command travels to the session, including direct transport.
    pub(crate) fn pause(&self) {
        let _handoff = self.handoff_mu.lock();
        self.inner.lock().unwrap().paused = true;
        self.close_all();
    }

    /// A partial frame may have started during the pause itself. Invalidate
    /// it before any session can observe the resumed policy.
    pub(crate) fn resume(&self) {
        let _handoff = self.handoff_mu.lock();
        let mut inner = self.inner.lock().unwrap();
        inner.paused = false;
        Self::publish_grants(&mut inner);
    }

    pub fn close_all(&self) -> usize {
        self.force_close(None)
    }

    fn force_close(&self, client: Option<&str>) -> usize {
        let _handoff = self.handoff_mu.lock();
        let matches = |id: &str| client.is_none_or(|c| c == id);
        let mut inner = self.inner.lock().unwrap();
        let mut cancelled = Vec::new();
        let mut hooks = Vec::new();
        inner.catalogs.retain(|_, catalog| {
            if !matches(&catalog.client_id) {
                return true;
            }
            cancelled.extend(catalog.cancel_tx.take());
            false
        });
        let Inner {
            apps,
            used_stream_ids,
            ..
        } = &mut *inner;
        apps.retain(|_, app| {
            if !matches(&app.client_id) {
                return true;
            }
            hooks.push(app.on_revoke.clone());
            cancelled.extend(app.cancel_tx.take());
            used_stream_ids.remove(&app.stream_id);
            false
        });

        // Removing a pairing also fences the desktop. A global pause leaves
        // the desktop registered so it can be resumed by the Host.
        if let Some(desk) = inner
            .desktop_session
            .as_ref()
            .filter(|d| matches(&d.client_id))
        {
            hooks.push(desk.on_revoke.clone());
            if client.is_some() {
                inner.desktop_session = None;
            }
        }
        let revoked = inner.controller_client_id.as_deref().is_some_and(matches);
        // Pausing the Host is not a transfer to another client. Keep the
        // existing desktop reservation through pause/resume, but fence its
        // input until release finishes. Its policy loop publishes the pause
        // with the negotiated text epoch, without a spurious takeover notice.
        let reserved_desktop = inner
            .desktop_session
            .as_ref()
            .filter(|d| inner.controller_client_id.as_deref() == Some(d.client_id.as_str()))
            .map(|d| d.client_id.clone());
        if revoked {
            inner.controller_client_id = None;
            inner.control_generation = next_generation(inner.control_generation);
        }
        drop(inner);
        // A cancelled task can be stuck in a network write. Drain the held
        // state ourselves before any subsequent registration or takeover.
        if self.drain(hooks) && revoked {
            let mut inner = self.inner.lock().unwrap();
            inner.controller_client_id = reserved_desktop.filter(|owner| {
                inner
                    .desktop_session
                    .as_ref()
                    .is_some_and(|desk| desk.client_id == *owner)
            });
            Self::publish_grants(&mut inner);
        }
        let count = cancelled.len();
        for cancel in cancelled {
            let _ = cancel.send(());
        }
        count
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
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    #[test]
    fn adr0001_shared_control_across_desktop_and_apps_with_generations() {
        let reg = RemoteAppRegistry::new();

        // Client A opens desktop + app -> both share control.
        let mut desktop_rx = reg.register_desktop("desk-1", "client-a");
        let desk_gen = desktop_rx.borrow().1;
        assert!(reg.desktop_accepts_input("desk-1", "client-a"));
        assert!(reg.desktop_is_controller("desk-1", "client-a", desk_gen));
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
        assert_eq!(
            desktop_rx.borrow_and_update().0.as_deref(),
            Some("client-b")
        );

        // Even if Desktop C connects while App B controls, there is NEVER split control:
        let _desk_c = reg.register_desktop("desk-3", "client-c");
        assert!(
            !reg.desktop_accepts_input("desk-3", "client-c"),
            "new desktop must not split control with existing remote-app controller"
        );
        assert!(reg.is_controller("client-b", gen_b));

        // Desktop C can reclaim control in place via desktop_takeover -> App B becomes read-only!
        let gen_c = reg.desktop_takeover("desk-3", "client-c").unwrap();
        assert!(reg.desktop_is_controller("desk-3", "client-c", gen_c));
        assert!(!reg.is_controller("client-b", gen_b));
        assert!(rx_b1.borrow().read_only);

        // Disconnecting A and B does NOT release C's control.
        drop(g_a1);
        drop(g_b1);
        assert_eq!(reg.controller_client_id().as_deref(), Some("client-c"));

        // Closing C's desktop releases control immediately.
        reg.unregister_desktop("desk-3", "client-c");
        assert_eq!(reg.controller_client_id(), None);
    }

    #[test]
    fn global_pause_drains_input_and_preserves_only_an_existing_desktop_reservation() {
        let reg = RemoteAppRegistry::new();
        let releases = Arc::new(AtomicUsize::new(0));
        let count = releases.clone();
        let mut grants = reg.register_desktop_with_hook(
            "desk",
            "a",
            Arc::new(move || {
                count.fetch_add(1, Ordering::AcqRel);
                true
            }),
        );
        let old = grants.borrow().1;
        reg.pause();
        assert_eq!(releases.load(Ordering::Acquire), 1);
        assert!(!reg.desktop_is_controller("desk", "a", old));
        let (owner, current) = grants.borrow_and_update().clone();
        assert_eq!(owner.as_deref(), Some("a"));
        assert!(!reg.desktop_is_controller("desk", "a", current));
        assert_eq!(reg.desktop_takeover("desk", "a"), None);
        assert_eq!(
            reg.with_desktop_control("desk", "a", current, || ()),
            ControlDispatch::NotController
        );
        reg.resume();
        assert!(!reg.desktop_is_controller("desk", "a", current));
        let resumed = grants.borrow_and_update().1;
        assert!(reg.desktop_is_controller("desk", "a", resumed));
        let (_b, _, _) = reg
            .register_app("b".into(), "b".into(), "b".into(), None)
            .unwrap();
        reg.takeover("b").unwrap();
        reg.close_all();
        assert_eq!(reg.controller_client_id(), None);
        reg.close_client("a");
        assert!(reg.desktop_takeover("desk", "a").is_none());
    }

    #[test]
    fn failed_disconnect_releases_every_sibling_before_new_input() {
        use std::sync::atomic::AtomicBool;
        let reg = RemoteAppRegistry::new();
        let can_release = Arc::new(AtomicBool::new(false));
        let old_key = Arc::new(AtomicBool::new(true));
        let late_release = Arc::new(AtomicBool::new(false));
        let sibling = {
            let can_release = can_release.clone();
            let old_key = old_key.clone();
            let late_release = late_release.clone();
            let reg = reg.clone();
            Arc::new(move || {
                if !can_release.load(Ordering::Acquire) {
                    return false;
                }
                if old_key.swap(false, Ordering::AcqRel)
                    && reg.controller_client_id().as_deref() == Some("b")
                {
                    late_release.store(true, Ordering::Release);
                }
                true
            })
        };
        let (a, _, _) = reg
            .register_app_with_hook("a".into(), "a".into(), "a".into(), None, {
                let attempts = AtomicUsize::new(0);
                Arc::new(move || attempts.fetch_add(1, Ordering::AcqRel) > 0)
            })
            .unwrap();
        let (other, _, _) = reg
            .register_app_with_hook("other".into(), "a".into(), "other".into(), None, sibling)
            .unwrap();
        let (_b, grant, _) = reg
            .register_app("b".into(), "b".into(), "b".into(), None)
            .unwrap();
        drop(a);
        assert!(reg.takeover("b").is_none(), "sibling key is still held");
        assert!(grant.borrow().read_only);
        can_release.store(true, Ordering::Release);
        let gen = reg.takeover("b").unwrap();
        assert!(!old_key.load(Ordering::Acquire));
        drop(other);
        assert!(reg.is_controller("b", gen));
        assert!(!late_release.load(Ordering::Acquire));
    }

    #[test]
    fn new_grant_updates_existing_app_and_desktop_for_the_same_client() {
        let reg = RemoteAppRegistry::new();
        let (a, _, _) = reg
            .register_app("a".into(), "a".into(), "a".into(), None)
            .unwrap();
        let (_b, mut existing, _) = reg
            .register_app("b".into(), "b".into(), "b".into(), None)
            .unwrap();
        let mut desk = reg.register_desktop("desk", "b");
        drop(a);
        assert!(existing.borrow_and_update().read_only);
        assert_eq!(desk.borrow_and_update().0, None);
        let (_new, new, _) = reg
            .register_app("new".into(), "b".into(), "new".into(), None)
            .unwrap();
        let grant = *new.borrow();
        assert!(!grant.read_only);
        assert_eq!(*existing.borrow_and_update(), grant);
        assert_eq!(
            *desk.borrow_and_update(),
            (Some("b".into()), grant.generation)
        );
        assert_eq!(reg.takeover("b"), Some(grant.generation));
    }

    #[test]
    fn release_callback_cannot_grant_recursively() {
        let reg = RemoteAppRegistry::new();
        let callback = reg.clone();
        let (_a, _, _) = reg
            .register_app_with_hook(
                "a".into(),
                "a".into(),
                "a".into(),
                None,
                Arc::new(move || {
                    assert_eq!(callback.takeover("b"), None);
                    assert_ne!(callback.controller_client_id().as_deref(), Some("a"));
                    true
                }),
            )
            .unwrap();
        let (_b, _, _) = reg
            .register_app("b".into(), "b".into(), "b".into(), None)
            .unwrap();
        assert!(reg.takeover("b").is_some());
        reg.close_client("a");
    }

    #[test]
    fn concurrent_takeover_waits_for_the_last_pointer_write() {
        use std::sync::Barrier;
        let reg = RemoteAppRegistry::new();
        let (_a, mut grants, _) = reg
            .register_app("a".into(), "a".into(), "a".into(), None)
            .unwrap();
        let (_b, _, _) = reg
            .register_app("b".into(), "b".into(), "b".into(), None)
            .unwrap();
        let start = reg.control_generation();
        let cursor = AtomicUsize::new(0);
        let inside = Barrier::new(2);
        let release = Barrier::new(2);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                assert_eq!(
                    reg.with_app_control("a", start, || {
                        inside.wait();
                        release.wait();
                        cursor.store(1, Ordering::Release);
                    }),
                    ControlDispatch::Executed(())
                );
            });
            inside.wait();
            assert!(reg.handoff_mu.try_lock().is_none());
            scope.spawn(|| {
                let next = reg.takeover("b").unwrap();
                assert_eq!(
                    reg.with_app_control("b", next, || {
                        assert_eq!(cursor.swap(2, Ordering::AcqRel), 1);
                    }),
                    ControlDispatch::Executed(())
                );
            });
            release.wait();
        });
        assert_eq!(cursor.load(Ordering::Acquire), 2);
        // A stale takeover result must never consume the newer grant as writable.
        let transient = reg.takeover("a").unwrap();
        let final_gen = reg.takeover("b").unwrap();
        assert_ne!(transient, final_gen);
        assert_eq!(
            *grants.borrow_and_update(),
            ControlGrant {
                read_only: true,
                generation: final_gen
            }
        );
    }

    #[test]
    fn rapid_synchronous_handoffs_invoke_release_hooks_before_granting_new_control() {
        let reg = RemoteAppRegistry::new();
        let a_releases = Arc::new(AtomicUsize::new(0));
        let b_releases = Arc::new(AtomicUsize::new(0));

        let a_cnt = a_releases.clone();
        let (_ga, _rxa, _ca) = reg
            .register_app_with_hook(
                "s-a".into(),
                "client-a".into(),
                "win:1".into(),
                Some(11),
                Arc::new(move || {
                    a_cnt.fetch_add(1, Ordering::AcqRel);
                    true
                }),
            )
            .unwrap();

        let b_cnt = b_releases.clone();
        let _desk_b = reg.register_desktop_with_hook(
            "desk-b",
            "client-b",
            Arc::new(move || {
                b_cnt.fetch_add(1, Ordering::AcqRel);
                true
            }),
        );

        // Synchronous A -> B -> A without any async yields MUST invoke both release hooks!
        assert!(reg.desktop_takeover("desk-b", "client-b").is_some());
        assert_eq!(a_releases.load(Ordering::Acquire), 1);
        assert!(reg.takeover("client-a").is_some());
        assert_eq!(b_releases.load(Ordering::Acquire), 1);
    }
}
