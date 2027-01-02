//! Application-layer client API for Remote Single-Application sessions (P3).
//!
//! Shared cleanly by the Mac GPUI client UI (`remote_apps_panel`, `remote_app_window`)
//! and local automation adapters (such as P4 MCP), enforcing strict single-window
//! target validation without ever falling back to full-desktop capture or input.

pub mod catalog;
pub mod favorites;
pub mod session;

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub(crate) const PANEL_CATALOG_REFRESH_INTERVAL: Duration = Duration::from_secs(5);

use deskpane_protocol::{
    KeyCode, MouseButton, RemoteAppAudioIsolation, RemoteAppEntry, RemoteAppLifecycleState,
    RemoteAppQuitResult, RemoteAppTarget, RemoteWindowInfo, REMOTE_APP_MAX_STREAM_ID,
    REMOTE_APP_MIN_STREAM_ID,
};
use parking_lot::Mutex;
use thiserror::Error;
use uuid::Uuid;

/// Human-readable label for a remote window: its live OS title when one is
/// known, falling back to the process/app name. Callers must use this (not
/// `app_name` alone) so the Mac title bar follows the remote window's
/// actual title (e.g. `Orca`) instead of a launch placeholder such as a
/// raw `app:` / `win:` id.
pub(crate) fn remote_app_display_title(window: &RemoteWindowInfo) -> String {
    if !window.title.trim().is_empty() {
        window.title.clone()
    } else {
        window.app_name.clone()
    }
}

pub use catalog::fetch_remote_app_inventory;
pub use favorites::RemoteAppFavoritesStore;
pub use session::{AppModifiers, RemoteAppEvents, RemoteAppSessionEvent, RemoteAppSessionHandle};

use crate::bridge::NativeBridge;
use crate::model::store::PairedHostRecord;
use crate::transport::HostTransport;

#[derive(Debug, Error, Clone)]
pub enum RemoteAppError {
    #[error("{0}")]
    UnsupportedHost(String),
    #[error("remote application session is not connected")]
    NotConnected,
    #[error("remote application or window not found: {0}")]
    NotFound(String),
    #[error("remote application action refused: {0}")]
    Restricted(String),
    #[error("bound window identifier does not match requested target")]
    TargetMismatch,
    #[error("remote window is currently unavailable: {0}")]
    Unavailable(String),
    #[error("quitting a remote application requires explicit confirmation")]
    QuitUnconfirmed,
    #[error("{}", deskpane_i18n::remote_app_quit_waiting())]
    QuitPending,
    #[error("transport error: {0}")]
    Transport(String),
}

/// App windows and the catalog use the same pairing observer as the
/// desktop. Only an authenticated refusal can establish revocation.
async fn connect_paired(
    record: &PairedHostRecord,
    transport: &dyn HostTransport,
    timeout: std::time::Duration,
) -> Result<crate::transport::ConnectedTransport, RemoteAppError> {
    use crate::model::state::TransportKind;
    use crate::transport::{TransportError, TransportTarget};

    let mut target = TransportTarget::new(
        record.address.clone(), record.port, Some(record.cert_fingerprint.clone()),
    );
    target.wanted = true;
    let changed = || {
        transport.identity_changed(record);
        RemoteAppError::Restricted(deskpane_i18n::host_identity_changed().into())
    };
    let mut connected = match tokio::time::timeout(timeout, transport.connect(&target)).await {
        Ok(Ok(c)) => c,
        Ok(Err(TransportError::FingerprintMismatch { .. } | TransportError::IrohIdentity(_))) => {
            return Err(changed());
        }
        Ok(Err(e)) => {
            transport.recheck_pairing(record);
            return Err(RemoteAppError::Transport(e.to_string()));
        }
        Err(_) => {
            transport.recheck_pairing(record);
            return Err(RemoteAppError::Transport("connection timed out".into()));
        }
    };
    let matches = !record.cert_fingerprint.is_empty()
        && if connected.transport_kind == TransportKind::Iroh {
            record.cert_fingerprint == connected.peer_fingerprint
                && record.host_id == format!("iroh:{}", connected.peer_fingerprint)
        } else {
            !record.host_id.starts_with(deskpane_iroh::PREFIX)
                && crate::model::store::constant_time_fingerprint_eq(
                    &record.cert_fingerprint, &connected.peer_fingerprint,
                )
        };
    if !matches {
        return Err(changed());
    }
    transport.watch_close(record, &mut connected);
    Ok(connected)
}

// Older Hosts cannot parse the remote application session discriminator.
// The same error also covers malformed Hello messages. Suggest checking the
// version only for that specific initial response, without claiming its cause.
fn handshake_error(error: &deskpane_protocol::ErrorMessage) -> String {
    use deskpane_protocol::ErrorCode;
    if error.fatal && error.code == ErrorCode::InvalidMessage && error.message == "Invalid initial message" {
        deskpane_i18n::remote_app_hello_rejected().into()
    } else if error.code == ErrorCode::Unsupported {
        deskpane_i18n::app_unsupported_host().into()
    } else {
        deskpane_i18n::peer_message(&error.message).to_owned()
    }
}

/// Authorized applications and open windows snapshot for one paired Host.
#[derive(Debug, Clone)]
pub struct RemoteAppInventory {
    pub host_id: String,
    pub apps: Vec<RemoteAppEntry>,
    pub windows: Vec<RemoteWindowInfo>,
    pub supports_process_audio: bool,
    pub refreshed_at: Instant,
}

/// Live summary of one open single-application session.
#[derive(Debug, Clone)]
pub struct RemoteAppSessionSummary {
    pub session_id: String,
    pub host_id: String,
    pub host_name: String,
    pub stream_id: u16,
    pub window: RemoteWindowInfo,
    pub lifecycle: RemoteAppLifecycleState,
    pub audio_isolation: RemoteAppAudioIsolation,
    pub audio_active: bool,
    /// Packets accepted by this window’s native audio player.
    pub audio_packets_delivered: u64,
    pub audio_error: Option<String>,
    pub audio_muted: bool,
    pub read_only: bool,
    pub focused: bool,
    pub disabled_features: Vec<String>,
    pub status_reason: Option<String>,
}

/// Scoped frame metadata captured strictly from a bound remote-app stream slot.
#[derive(Debug, Clone)]
pub struct CapturedWindowFrame {
    pub session_id: String,
    pub window_id: String,
    pub stream_id: u16,
    pub width: u32,
    pub height: u32,
    pub pixel_format: u32,
    pub sequence: u64,
}

/// Scoped mouse actions targeting a bound remote-app window.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ScopedWindowMouseAction {
    Move { norm_x: f64, norm_y: f64 },
    Button {
        button: MouseButton,
        pressed: bool,
        at: Option<(f64, f64)>,
    },
    Wheel { delta_x: i32, delta_y: i32 },
}

#[derive(Debug, Clone)]
pub(crate) enum RemoteAppCatalogState {
    Idle,
    Loading,
    Ready(RemoteAppInventory),
    /// A refresh is in flight; the last valid inventory stays visible.
    Refreshing(RemoteAppInventory),
    Unsupported(String),
    Error(String),
}

/// Bounded exponential backoff before an automatic catalog retry after a
/// failed refresh (manual refresh is never delayed by this).
fn catalog_retry_backoff(failures: u32) -> Duration {
    let shift = failures.saturating_sub(1).min(4);
    Duration::from_secs((5u64 << shift).min(60))
}

struct CatalogEntry {
    // Each request owns a fresh allocation, even if the same credentials
    // are restored after unpairing. Only the latest request can publish.
    request: Arc<PairedHostRecord>,
    state: RemoteAppCatalogState,
}

impl CatalogEntry {
    fn recover_cancelled(&mut self) {
        // A cancelled fetch leaves only the cache's reference. Restore
        // the snapshot with its original age so it can be refreshed again.
        if Arc::strong_count(&self.request) == 1 {
            self.state = match std::mem::replace(&mut self.state, RemoteAppCatalogState::Idle) {
                RemoteAppCatalogState::Loading => RemoteAppCatalogState::Idle,
                RemoteAppCatalogState::Refreshing(inv) => RemoteAppCatalogState::Ready(inv),
                other => other,
            };
        }
    }
}

struct ManagerState {
    next_stream_id: u16,
    used_stream_ids: HashSet<u16>,
    sessions: HashMap<String, Arc<RemoteAppSessionHandle>>,
    inventories: HashMap<String, CatalogEntry>,
    last_panel_launch: Option<(String, String)>,
    catalog_failures: HashMap<String, u32>,
    catalog_retry_after: HashMap<String, Instant>,
}

/// Thread-safe client coordinator for all concurrent remote single-application sessions.
pub struct RemoteAppManager {
    bridge: Arc<NativeBridge>,
    favorites: RemoteAppFavoritesStore,
    state: Mutex<ManagerState>,
}

impl RemoteAppManager {
    pub fn new(bridge: Arc<NativeBridge>) -> Self {
        Self::with_favorites(bridge, RemoteAppFavoritesStore::open_default())
    }

    pub fn with_favorites(bridge: Arc<NativeBridge>, favorites: RemoteAppFavoritesStore) -> Self {
        Self {
            bridge,
            favorites,
            state: Mutex::new(ManagerState {
                next_stream_id: REMOTE_APP_MIN_STREAM_ID,
                used_stream_ids: HashSet::new(),
                sessions: HashMap::new(),
                inventories: HashMap::new(),
                last_panel_launch: None,
                catalog_failures: HashMap::new(),
                catalog_retry_after: HashMap::new(),
            }),
        }
    }

    pub fn favorites(&self) -> &RemoteAppFavoritesStore {
        &self.favorites
    }

    pub fn cached_inventory(&self, host_id: &str) -> Option<RemoteAppInventory> {
        match &self.state.lock().inventories.get(host_id)?.state {
            RemoteAppCatalogState::Ready(inventory)
            | RemoteAppCatalogState::Refreshing(inventory) => Some(inventory.clone()),
            _ => None,
        }
    }

    pub(crate) fn catalog_state(&self, host: &PairedHostRecord, own: &str) -> RemoteAppCatalogState {
        let mut state = self.state.lock();
        let Some(entry) = state.inventories.get_mut(&host.host_id) else {
            return RemoteAppCatalogState::Idle;
        };
        if !host.effective_pairing(own).same_pairing(&entry.request) {
            return RemoteAppCatalogState::Idle;
        }
        entry.recover_cancelled();
        entry.state.clone()
    }

    /// A `Ready` snapshot is stale once its inventory is older than
    /// [`PANEL_CATALOG_REFRESH_INTERVAL`]. The panel defers a refresh in
    /// that case so newly launched windows (e.g. an app opened after the
    /// panel was first shown) appear without a manual refresh click.
    pub(crate) fn catalog_refresh_due(&self, host: &PairedHostRecord, own: &str) -> bool {
        let mut state = self.state.lock();
        let Some(entry) = state.inventories.get_mut(&host.host_id) else {
            return false;
        };
        if !host.effective_pairing(own).same_pairing(&entry.request) {
            return false;
        }
        entry.recover_cancelled();
        let stale = matches!(
            &entry.state,
            RemoteAppCatalogState::Ready(inv)
                if inv.refreshed_at.elapsed() >= PANEL_CATALOG_REFRESH_INTERVAL
        );
        stale && state.catalog_retry_after.get(&host.host_id).is_none_or(|after| Instant::now() >= *after)
    }

    pub(crate) fn reconcile_catalogs(&self, hosts: &[PairedHostRecord], own: &str) {
        self.state.lock().inventories.retain(|id, entry| {
            hosts.iter().any(|host| host.host_id == *id
                && host.effective_pairing(own).same_pairing(&entry.request))
        });
    }

    pub(crate) fn begin_catalog(&self, host: &PairedHostRecord, own: &str) -> Arc<PairedHostRecord> {
        let request = Arc::new(host.effective_pairing(own).into_owned());
        let mut state = self.state.lock();
        // Preserve the current pairing's last valid list while refreshing
        // so a slow response does not blank the panel.
        let preserved = state
            .inventories
            .get(&host.host_id)
            .filter(|entry| host.effective_pairing(own).same_pairing(&entry.request))
            .and_then(|entry| match &entry.state {
                RemoteAppCatalogState::Ready(inv)
                | RemoteAppCatalogState::Refreshing(inv) => Some(inv.clone()),
                _ => None,
            });
        state.inventories.insert(host.host_id.clone(), CatalogEntry {
            request: request.clone(),
            state: match preserved {
                Some(inv) => RemoteAppCatalogState::Refreshing(inv),
                None => RemoteAppCatalogState::Loading,
            },
        });
        request
    }

    pub(crate) fn finish_catalog(
        &self,
        request: &Arc<PairedHostRecord>,
        result: &Result<RemoteAppInventory, RemoteAppError>,
    ) -> bool {
        let mut state = self.state.lock();
        let is_current = state
            .inventories
            .get(&request.host_id)
            .is_some_and(|entry| Arc::ptr_eq(&entry.request, request));
        if !is_current {
            return false;
        }
        // Decide the next state (and any retry bookkeeping) from an
        // immutable snapshot first; `state` cannot be borrowed twice.
        let current_state = state.inventories.get(&request.host_id).map(|e| &e.state);
        let is_refresh_failure = matches!((current_state, result), (Some(RemoteAppCatalogState::Refreshing(_)), Err(_)));
        let preserved = match (current_state, result) {
            (Some(RemoteAppCatalogState::Refreshing(inv)), Err(_)) => Some(inv.clone()),
            _ => None,
        };
        let next = match result {
            Ok(inv) => RemoteAppCatalogState::Ready(inv.clone()),
            Err(RemoteAppError::UnsupportedHost(msg)) => {
                RemoteAppCatalogState::Unsupported(msg.clone())
            }
            Err(err) => match preserved {
                Some(inv) => RemoteAppCatalogState::Ready(inv),
                None => RemoteAppCatalogState::Error(err.to_string()),
            },
        };
        match result {
            Ok(_) => {
                state.catalog_failures.remove(&request.host_id);
                state.catalog_retry_after.remove(&request.host_id);
            }
            Err(_) if is_refresh_failure => {
                let failures = {
                    let failures = state
                        .catalog_failures
                        .entry(request.host_id.clone())
                        .or_insert(0);
                    *failures += 1;
                    *failures
                };
                state.catalog_retry_after.insert(
                    request.host_id.clone(),
                    Instant::now() + catalog_retry_backoff(failures),
                );
            }
            _ => {}
        }
        state
            .inventories
            .get_mut(&request.host_id)
            .expect("checked above")
            .state = next;
        true
    }

    pub async fn list_remote_apps(
        &self,
        record: PairedHostRecord,
        client_id: String,
        client_name: String,
        transport: Arc<dyn HostTransport>,
    ) -> Result<RemoteAppInventory, RemoteAppError> {
        let request = self.begin_catalog(&record, &client_id);
        let result = fetch_remote_app_inventory(record, client_id, client_name, transport).await;
        self.finish_catalog(&request, &result);
        result
    }

    /// The catalog row and favorite share a button gesture. A second
    /// click may arrive even after a fast Host has answered Welcome.
    /// Independent API requests can still open multiple instances.
    pub(crate) fn accept_panel_launch(&self, host_id: &str, app_id: &str, count: usize) -> bool {
        let mut state = self.state.lock();
        if count > 1 && state.last_panel_launch.as_ref().is_some_and(|(host, app)|
            host == host_id && app == app_id
        ) {
            return false;
        }
        state.last_panel_launch = Some((host_id.to_owned(), app_id.to_owned()));
        !state.sessions.values().any(|session| {
            let summary = session.summary();
            summary.host_id == host_id && summary.lifecycle == RemoteAppLifecycleState::Launching
                && summary.window.window_id.is_empty()
                && summary.window.app_id.as_deref() == Some(app_id)
        })
    }

    pub fn launch_remote_app(
        self: &Arc<Self>,
        record: PairedHostRecord,
        client_id: String,
        client_name: String,
        app_id: String,
        transport: Arc<dyn HostTransport>,
    ) -> Result<(Arc<RemoteAppSessionHandle>, RemoteAppEvents), RemoteAppError> {
        deskpane_protocol::validate_opaque_remote_id("app_id", &app_id)
            .map_err(RemoteAppError::Restricted)?;
        self.open_session(
            record,
            client_id,
            client_name,
            RemoteAppTarget::Launch { app_id },
            transport,
        )
    }

    pub fn attach_remote_window(
        self: &Arc<Self>,
        record: PairedHostRecord,
        client_id: String,
        client_name: String,
        window_id: String,
        transport: Arc<dyn HostTransport>,
    ) -> Result<(Arc<RemoteAppSessionHandle>, RemoteAppEvents), RemoteAppError> {
        deskpane_protocol::validate_opaque_remote_id("window_id", &window_id)
            .map_err(RemoteAppError::Restricted)?;
        self.open_session(
            record,
            client_id,
            client_name,
            RemoteAppTarget::Attach { window_id },
            transport,
        )
    }

    fn open_session(
        self: &Arc<Self>,
        record: PairedHostRecord,
        client_id: String,
        client_name: String,
        target: RemoteAppTarget,
        transport: Arc<dyn HostTransport>,
    ) -> Result<(Arc<RemoteAppSessionHandle>, RemoteAppEvents), RemoteAppError> {
        let session_id = format!("mac_rapp_{}", Uuid::new_v4());
        let stream_id = self.allocate_stream_id()?;
        let manager = Arc::downgrade(self);
        let cleanup_id = session_id.clone();
        let on_close = Box::new(move || {
            if let Some(mgr) = manager.upgrade() {
                let mut st = mgr.state.lock();
                st.sessions.remove(&cleanup_id);
                st.used_stream_ids.remove(&stream_id);
            }
        });
        // Publish before the runner can remove a failed connection.
        let mut state = self.state.lock();
        if let RemoteAppTarget::Attach { window_id } = &target {
            if state.sessions.values().any(|s| s.host_id() == record.host_id
                && s.summary().window.window_id == *window_id)
            {
                state.used_stream_ids.remove(&stream_id);
                return Err(RemoteAppError::Restricted("window is already opening or attached".into()));
            }
        }
        let (handle, rx) = RemoteAppSessionHandle::spawn(
            session_id.clone(),
            record,
            client_id,
            client_name,
            target,
            stream_id,
            transport,
            self.bridge.clone(),
            on_close,
        );
        state.sessions.insert(session_id, handle.clone());
        Ok((handle, rx))
    }

    fn allocate_stream_id(&self) -> Result<u16, RemoteAppError> {
        let mut st = self.state.lock();
        let span = usize::from(REMOTE_APP_MAX_STREAM_ID - REMOTE_APP_MIN_STREAM_ID + 1);
        for _ in 0..span {
            let candidate = st.next_stream_id;
            st.next_stream_id = if candidate >= REMOTE_APP_MAX_STREAM_ID {
                REMOTE_APP_MIN_STREAM_ID
            } else {
                candidate + 1
            };
            if st.used_stream_ids.insert(candidate) {
                return Ok(candidate);
            }
        }
        Err(RemoteAppError::Unavailable(
            "no free local stream slot for remote application".into(),
        ))
    }

    pub(crate) fn request_decoder_key(&self, slot: u16) {
        let session = self.state.lock().sessions.values().find(|s| s.stream_id() == slot).cloned();
        if let Some(session) = session {
            session.request_keyframe(0);
        }
    }

    pub fn list_remote_app_sessions(&self) -> Vec<RemoteAppSessionSummary> {
        self.state
            .lock()
            .sessions
            .values()
            .map(|s| s.summary())
            .collect()
    }

    pub fn get_session(&self, session_id: &str) -> Option<Arc<RemoteAppSessionHandle>> {
        self.state.lock().sessions.get(session_id).cloned()
    }

    pub fn find_session_for_window(
        &self,
        host_id: &str,
        window_id: &str,
    ) -> Option<Arc<RemoteAppSessionHandle>> {
        self.state.lock().sessions.values().find_map(|s| {
            let summary = s.summary();
            (summary.host_id == host_id && summary.window.window_id == window_id)
                .then(|| s.clone())
        })
    }

    pub fn disconnect_remote_app(&self, session_id: &str) -> bool {
        let session = self.state.lock().sessions.remove(session_id);
        if let Some(session) = session {
            session.disconnect();
            true
        } else {
            false
        }
    }

    pub fn disconnect_host_sessions(&self, host_id: &str) {
        let matches: Vec<_> = {
            let mut st = self.state.lock();
            st.inventories.remove(host_id);
            let ids: Vec<String> = st
                .sessions
                .iter()
                .filter_map(|(id, s)| (s.host_id() == host_id).then(|| id.clone()))
                .collect();
            ids.into_iter()
                .filter_map(|id| st.sessions.remove(&id))
                .collect()
        };
        for s in matches {
            s.disconnect();
        }
    }

    pub async fn quit_remote_app(
        &self,
        session_id: &str,
        confirm: bool,
    ) -> Result<RemoteAppQuitResult, RemoteAppError> {
        let session = self
            .get_session(session_id)
            .ok_or_else(|| RemoteAppError::NotFound(session_id.to_string()))?;
        session.request_quit_wait(confirm).await
    }

    /// Reads the latest frame metadata strictly from the bound window's `stream_id` slot.
    /// Fails closed if the session is disconnected, paused, or `expected_window_id` mismatches.
    pub fn capture_window_frame(
        &self,
        session_id: &str,
        expected_window_id: &str,
    ) -> Result<CapturedWindowFrame, RemoteAppError> {
        let session = self
            .get_session(session_id)
            .ok_or_else(|| RemoteAppError::NotFound(session_id.to_string()))?;
        let _ = session.validate_target(expected_window_id)?;
        session.with_current_frame(|latest| CapturedWindowFrame {
            session_id: session_id.to_string(),
            window_id: expected_window_id.to_string(),
            stream_id: session.stream_id(),
            width: latest.width,
            height: latest.height,
            pixel_format: latest.pixel_format,
            sequence: latest.sequence,
        }).ok_or_else(|| RemoteAppError::Unavailable(deskpane_i18n::app_capture_failed().into()))
    }

    pub fn send_window_mouse(
        &self,
        session_id: &str,
        expected_window_id: &str,
        action: ScopedWindowMouseAction,
    ) -> Result<(), RemoteAppError> {
        let session = self
            .get_session(session_id)
            .ok_or_else(|| RemoteAppError::NotFound(session_id.to_string()))?;
        let _ = session.validate_target(expected_window_id)?;
        match action {
            ScopedWindowMouseAction::Move { norm_x, norm_y } => {
                session.send_mouse_move(norm_x, norm_y)
            }
            ScopedWindowMouseAction::Button {
                button,
                pressed,
                at,
            } => {
                if let Some((nx, ny)) = at {
                    return session.send_button_at(nx, ny, button, pressed);
                }
                session.send_mouse_button(button, pressed)
            }
            ScopedWindowMouseAction::Wheel { delta_x, delta_y } => {
                session.send_mouse_wheel(delta_x, delta_y)
            }
        }
    }

    pub fn send_window_key(
        &self,
        session_id: &str,
        expected_window_id: &str,
        key: KeyCode,
        pressed: bool,
        repeat: bool,
    ) -> Result<(), RemoteAppError> {
        let session = self
            .get_session(session_id)
            .ok_or_else(|| RemoteAppError::NotFound(session_id.to_string()))?;
        let _ = session.validate_target(expected_window_id)?;
        session.send_key(key, pressed, repeat)
    }

    pub fn release_window_input(&self, session_id: &str, reason: &str) {
        if let Some(session) = self.get_session(session_id) {
            session.release_all_input(reason);
        }
    }

    /// Emergency stop helper: releases held keys/buttons on every active remote-app session.
    pub fn release_all_remote_app_inputs(&self, reason: &str) {
        let sessions: Vec<_> = self.state.lock().sessions.values().cloned().collect();
        for s in sessions {
            s.release_all_input(reason);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn window(title: &str, app_name: &str) -> RemoteWindowInfo {
        RemoteWindowInfo {
            window_id: "win:0000000000200db0:1:1".into(),
            hwnd: 0x200DB0,
            pid: 171996,
            app_id: None,
            app_name: app_name.into(),
            title: title.into(),
            x: 0,
            y: 0,
            width: 960,
            height: 640,
            dpi_scale: 1.0,
            minimized: false,
            elevated: false,
            protected: false,
            attachable: true,
            unavailable_reason: None,
            composite_rect: None,
        }
    }

    #[test]
    fn display_title_prefers_live_title_over_app_name() {
        assert_eq!(remote_app_display_title(&window("Orca", "Orca")), "Orca");
        assert_eq!(
            remote_app_display_title(&window("magpie — Untitled", "magpie")),
            "magpie — Untitled"
        );
    }

    #[test]
    fn display_title_falls_back_to_app_name_when_title_is_empty() {
        assert_eq!(remote_app_display_title(&window("", "magpie")), "magpie");
        assert_eq!(remote_app_display_title(&window("   ", "magpie")), "magpie");
    }

    fn test_host(host_id: &str) -> PairedHostRecord {
        PairedHostRecord {
            host_id: host_id.into(),
            host_name: "Host".into(),
            address: "127.0.0.1".into(),
            port: 1,
            cert_fingerprint: "test".into(),
            auth_token: "token".into(),
            clipboard_enabled: false,
            selected_display_id: None,
            client_id: None,
            wake_interfaces: Vec::new(),
            power_capable: None,
        }
    }

    fn test_inventory(host_id: &str) -> RemoteAppInventory {
        RemoteAppInventory {
            host_id: host_id.into(),
            apps: Vec::new(),
            windows: Vec::new(),
            supports_process_audio: false,
            refreshed_at: Instant::now(),
        }
    }

    fn test_manager() -> Arc<RemoteAppManager> {
        let (bridge, _, _, _) = crate::bridge::NativeBridge::decode_only();
        Arc::new(RemoteAppManager::with_favorites(
            Arc::new(bridge),
            RemoteAppFavoritesStore::new(std::path::PathBuf::from("/tmp/deskpane-test-favorites.json")),
        ))
    }

    #[test]
    fn refresh_preserves_last_valid_catalog_and_failed_refresh_restores_it() {
        let manager = test_manager();
        let host = test_host("host-1");
        let first = manager.begin_catalog(&host, "mac");
        assert!(manager.finish_catalog(&first, &Ok(test_inventory("host-1"))));
        assert!(matches!(
            manager.catalog_state(&host, "mac"),
            RemoteAppCatalogState::Ready(_)
        ));
        // Slow refresh: the previous list stays visible as Refreshing.
        let refresh = manager.begin_catalog(&host, "mac");
        match manager.catalog_state(&host, "mac") {
            RemoteAppCatalogState::Refreshing(inv) => assert_eq!(inv.host_id, "host-1"),
            other => panic!("expected Refreshing, got {other:?}"),
        }
        // Failure restores the last valid list and backs off retries.
        assert!(manager.finish_catalog(
            &refresh,
            &Err(RemoteAppError::Transport("slow host".into()))
        ));
        assert!(matches!(
            manager.catalog_state(&host, "mac"),
            RemoteAppCatalogState::Ready(_)
        ));
        assert!(
            !manager.catalog_refresh_due(&host, "mac"),
            "a just-failed refresh must not immediately retry"
        );
        assert_eq!(catalog_retry_backoff(1), Duration::from_secs(5));
        assert_eq!(catalog_retry_backoff(2), Duration::from_secs(10));
        assert_eq!(catalog_retry_backoff(20), Duration::from_secs(60));
    }

    #[test]
    fn cancelled_catalog_refresh_keeps_snapshot_and_allows_retry() {
        let manager = test_manager();
        let host = test_host("cancelled");
        let mut inventory = test_inventory(&host.host_id);
        inventory.refreshed_at -= PANEL_CATALOG_REFRESH_INTERVAL;
        let initial = manager.begin_catalog(&host, "mac");
        assert!(manager.finish_catalog(&initial, &Ok(inventory)));
        let pending = manager.begin_catalog(&host, "mac");
        assert!(!manager.catalog_refresh_due(&host, "mac"));
        drop(pending);
        assert!(manager.catalog_refresh_due(&host, "mac"));
        assert!(matches!(manager.catalog_state(&host, "mac"), RemoteAppCatalogState::Ready(_)));
        let retry = manager.begin_catalog(&host, "mac");
        assert!(manager.finish_catalog(&retry, &Ok(test_inventory(&host.host_id))));
        assert!(!manager.catalog_refresh_due(&host, "mac"));
    }

    #[test]
    fn out_of_order_catalog_completion_is_rejected() {
        let manager = test_manager();
        let host = test_host("host-2");
        let stale = manager.begin_catalog(&host, "mac");
        let current = manager.begin_catalog(&host, "mac");
        assert!(!manager.finish_catalog(&stale, &Ok(test_inventory("host-2"))));
        assert!(matches!(
            manager.catalog_state(&host, "mac"),
            RemoteAppCatalogState::Loading
        ));
        assert!(manager.finish_catalog(&current, &Ok(test_inventory("host-2"))));
        assert!(matches!(
            manager.catalog_state(&host, "mac"),
            RemoteAppCatalogState::Ready(_)
        ));
    }

    #[test]
    fn first_load_failure_surfaces_error() {
        let manager = test_manager();
        let host = test_host("host-3");
        let request = manager.begin_catalog(&host, "mac");
        assert!(manager.finish_catalog(
            &request,
            &Err(RemoteAppError::Transport("host down".into()))
        ));
        assert!(matches!(
            manager.catalog_state(&host, "mac"),
            RemoteAppCatalogState::Error(_)
        ));
    }
}
