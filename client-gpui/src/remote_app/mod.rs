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
    RemoteAppQuitResult, RemoteAppTarget, RemoteWindowInfo, REMOTE_APP_MAX_SNAPSHOT_WINDOWS,
    REMOTE_APP_MAX_STREAM_ID, REMOTE_APP_MIN_STREAM_ID,
};
use gpui_kit::RenderImage;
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

/// Grouping key used to detect when the same application has multiple running
/// windows on a Host so their tiles display distinguishing window labels.
pub(crate) fn running_window_app_group_key(win: &RemoteWindowInfo) -> String {
    if let Some(app_id) = win.app_id.as_deref().filter(|s| !s.trim().is_empty()) {
        format!("id:{app_id}")
    } else {
        format!("name:{}", win.app_name.trim().to_ascii_lowercase())
    }
}

/// Concise tile label for a running window.
/// - Single window of an app: shows `app_name` (falling back to `title`).
/// - Multiple windows of the same app: surfaces the distinguishing window title
///   (putting the unique suffix first if `title` starts with `app_name`), or
///   falls back to `"{app_name} #{index}"` when titles are identical/empty.
pub(crate) fn running_window_tile_label(
    win: &RemoteWindowInfo,
    same_app_count: usize,
    same_app_index: usize,
) -> String {
    let app = win.app_name.trim();
    let title = win.title.trim();
    let base = if !app.is_empty() { app } else { title };
    if same_app_count <= 1 {
        return base.to_string();
    }
    if title.is_empty() || title.eq_ignore_ascii_case(app) {
        return format!("{base} #{same_app_index}");
    }
    if !app.is_empty() {
        let lower_title = title.to_ascii_lowercase();
        let lower_app = app.to_ascii_lowercase();
        for sep in [" - ", " — ", " – ", ": ", " · "] {
            let prefix = format!("{lower_app}{sep}");
            if lower_title.starts_with(&prefix) {
                let suffix = title[app.len() + sep.len()..].trim();
                if !suffix.is_empty() {
                    return format!("{suffix} · {app}");
                }
            }
        }
    }
    title.to_string()
}

/// Hover tooltip for a running window tile: always reveals the full window
/// title alongside the app name (if distinct) and any minimized/restricted state.
pub(crate) fn running_window_tooltip(win: &RemoteWindowInfo) -> String {
    let app = win.app_name.trim();
    let title = win.title.trim();
    let header = if title.is_empty() {
        app.to_string()
    } else if app.is_empty() || title.to_ascii_lowercase().contains(&app.to_ascii_lowercase()) {
        title.to_string()
    } else {
        format!("{title} — {app}")
    };
    if let Some(reason) = &win.unavailable_reason
        && !reason.trim().is_empty()
    {
        format!("{header} · {}", deskpane_i18n::peer_message(reason))
    } else if win.protected {
        format!("{header} · {}", deskpane_i18n::app_window_protected())
    } else if win.elevated {
        format!("{header} · {}", deskpane_i18n::app_window_elevated())
    } else if win.minimized {
        format!("{header} · {}", deskpane_i18n::app_window_minimized())
    } else if !win.attachable {
        format!("{header} · {}", deskpane_i18n::remote_app_restricted())
    } else {
        header
    }
}

pub use catalog::{fetch_remote_app_inventory, fetch_remote_app_snapshots};
pub use favorites::{FavoriteApp, RemoteAppFavoritesStore};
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
    pub supports_app_snapshots: bool,
    pub refreshed_at: Instant,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum FavoriteLaunchState {
    Idle,
    Launching,
    Failed(String),
}

/// One tile in the device home hero preview's bottom application strip.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum PreviewTile {
    RunningWindow {
        window: RemoteWindowInfo,
        /// Matching catalog entry `app_id`, if this window corresponds to an entry
        /// in the Host's application catalog. `None` hides favorite controls.
        catalog_app_id: Option<String>,
        catalog_app_name: Option<String>,
        is_favorite: bool,
        open_session_id: Option<String>,
    },
    FavoriteStopped {
        app_id: String,
        name: String,
        /// True when the catalog loaded cleanly and this `app_id` is absent or not launchable.
        unavailable: bool,
        launch_state: FavoriteLaunchState,
    },
}

/// Builds the ordered list of tiles for the hero preview's bottom strip:
/// 1. Favorited apps in insertion order:
///    - If the favorited app has one or more running windows, those windows occupy
///      its slot consecutively (no duplicate launch tile).
///    - Otherwise, a stopped favorite launch tile occupies its slot (marked
///      unavailable if the catalog loaded and no longer lists it as launchable).
/// 2. Remaining running windows in Host-reported order.
pub(crate) fn build_preview_tiles(
    host_id: &str,
    favorites: &[FavoriteApp],
    inventory: Option<&RemoteAppInventory>,
    open_sessions: &[RemoteAppSessionSummary],
    launch_states: &HashMap<String, FavoriteLaunchState>,
) -> Vec<PreviewTile> {
    let mut tiles = Vec::new();
    let catalog_by_id: HashMap<&str, &RemoteAppEntry> = inventory
        .map(|inv| inv.apps.iter().map(|a| (a.app_id.as_str(), a)).collect())
        .unwrap_or_default();
    let windows: &[RemoteWindowInfo] = inventory.map(|inv| inv.windows.as_slice()).unwrap_or(&[]);

    let find_open_session = |window_id: &str| -> Option<String> {
        open_sessions.iter().find_map(|s| {
            (s.host_id == host_id && s.window.window_id == window_id).then(|| s.session_id.clone())
        })
    };

    let mut emitted_windows: HashSet<&str> = HashSet::new();

    // 1. Favorites first, in fixed insertion order.
    for fav in favorites {
        let matching_windows: Vec<&RemoteWindowInfo> = windows
            .iter()
            .filter(|w| w.app_id.as_deref() == Some(fav.app_id.as_str()))
            .collect();
        if !matching_windows.is_empty() {
            let cat_entry = catalog_by_id.get(fav.app_id.as_str()).copied();
            let resolved_name = cat_entry
                .map(|a| a.name.clone())
                .unwrap_or_else(|| fav.display_name().to_string());
            for win in matching_windows {
                emitted_windows.insert(win.window_id.as_str());
                tiles.push(PreviewTile::RunningWindow {
                    window: win.clone(),
                    catalog_app_id: Some(fav.app_id.clone()),
                    catalog_app_name: Some(resolved_name.clone()),
                    is_favorite: true,
                    open_session_id: find_open_session(&win.window_id),
                });
            }
        } else {
            let cat_entry = catalog_by_id.get(fav.app_id.as_str()).copied();
            let name = cat_entry
                .map(|a| a.name.clone())
                .unwrap_or_else(|| fav.display_name().to_string());
            let unavailable = inventory.is_some()
                && cat_entry.is_none_or(|entry| !entry.launchable);
            let launch_state = if unavailable {
                FavoriteLaunchState::Idle
            } else {
                launch_states
                    .get(&fav.app_id)
                    .cloned()
                    .unwrap_or(FavoriteLaunchState::Idle)
            };
            tiles.push(PreviewTile::FavoriteStopped {
                app_id: fav.app_id.clone(),
                name,
                unavailable,
                launch_state,
            });
        }
    }

    // 2. All other running windows in Host order.
    for win in windows {
        if emitted_windows.contains(win.window_id.as_str()) {
            continue;
        }
        let cat_entry = win
            .app_id
            .as_deref()
            .and_then(|id| catalog_by_id.get(id).copied());
        tiles.push(PreviewTile::RunningWindow {
            window: win.clone(),
            catalog_app_id: cat_entry.map(|a| a.app_id.clone()),
            catalog_app_name: cat_entry.map(|a| a.name.clone()),
            is_favorite: false,
            open_session_id: find_open_session(&win.window_id),
        });
    }

    tiles
}

/// Orders catalog apps for the `+` launcher modal: favorited apps first (in
/// favorite insertion order), followed by remaining apps, filtered by optional
/// case-insensitive name query.
pub(crate) fn sorted_launcher_apps<'a>(
    apps: &'a [RemoteAppEntry],
    favorites: &[FavoriteApp],
    query: &str,
) -> Vec<(&'a RemoteAppEntry, bool)> {
    let q = query.trim().to_lowercase();
    let matches = |app: &RemoteAppEntry| q.is_empty() || app.name.to_lowercase().contains(&q);
    let fav_order: HashMap<&str, usize> = favorites
        .iter()
        .enumerate()
        .map(|(idx, f)| (f.app_id.as_str(), idx))
        .collect();

    let mut favs: Vec<(usize, &'a RemoteAppEntry)> = Vec::new();
    let mut others: Vec<&'a RemoteAppEntry> = Vec::new();
    for app in apps {
        if !matches(app) {
            continue;
        }
        if let Some(&pos) = fav_order.get(app.app_id.as_str()) {
            favs.push((pos, app));
        } else {
            others.push(app);
        }
    }
    favs.sort_by_key(|(pos, _)| *pos);
    let mut out = Vec::with_capacity(favs.len() + others.len());
    for (_, app) in favs {
        out.push((app, true));
    }
    for app in others {
        out.push((app, false));
    }
    out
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

/// Bounded backoff before retrying a window whose snapshot previously returned
/// `None` or failed (e.g. transient timeout or locked screen).
fn snapshot_retry_backoff(attempts: u32) -> Duration {
    let shift = attempts.saturating_sub(1).min(2);
    Duration::from_secs((15u64 << shift).min(60))
}

enum CachedWindowSnapshot {
    Ready(Arc<RenderImage>),
    Missing {
        retry_after: Instant,
        attempts: u32,
    },
}

impl CachedWindowSnapshot {
    fn into_image(self) -> Option<Arc<RenderImage>> {
        match self {
            Self::Ready(image) => Some(image),
            Self::Missing { .. } => None,
        }
    }

    fn take_image(&mut self) -> Option<Arc<RenderImage>> {
        match self {
            Self::Ready(_) => {
                let old = std::mem::replace(
                    self,
                    Self::Missing {
                        retry_after: Instant::now(),
                        attempts: 0,
                    },
                );
                old.into_image()
            }
            Self::Missing { .. } => None,
        }
    }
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
    /// In-memory per-host window snapshots (with retry backoff for transient misses).
    window_snapshots: HashMap<String, HashMap<String, CachedWindowSnapshot>>,
    /// Active background snapshot fetch per host, keyed by its owning generation.
    snapshot_in_flight: HashMap<String, u64>,
    /// Monotonic generation per host so stale snapshot replies after refresh/offline are ignored.
    snapshot_gen: HashMap<String, u64>,
    /// Retired GPUI `RenderImage`s waiting to be dropped from the window image atlas.
    retired_images: Vec<Arc<RenderImage>>,
    /// Per-host, per-app quick-launch status for stopped favorite tiles.
    favorite_launches: HashMap<String, HashMap<String, FavoriteLaunchState>>,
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
                window_snapshots: HashMap::new(),
                snapshot_in_flight: HashMap::new(),
                snapshot_gen: HashMap::new(),
                retired_images: Vec::new(),
                favorite_launches: HashMap::new(),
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
        let mut st = self.state.lock();
        let valid_ids: HashSet<String> = hosts.iter().map(|h| h.host_id.clone()).collect();
        st.inventories.retain(|id, entry| {
            hosts.iter().any(|host| {
                host.host_id == *id && host.effective_pairing(own).same_pairing(&entry.request)
            })
        });
        let removed_hosts: Vec<String> = st
            .window_snapshots
            .keys()
            .filter(|id| !valid_ids.contains(*id))
            .cloned()
            .collect();
        for host_id in removed_hosts {
            if let Some(snaps) = st.window_snapshots.remove(&host_id) {
                st.retired_images
                    .extend(snaps.into_values().filter_map(CachedWindowSnapshot::into_image));
            }
            st.snapshot_in_flight.remove(&host_id);
            st.favorite_launches.remove(&host_id);
        }
    }

    pub(crate) fn window_snapshot(&self, host_id: &str, window_id: &str) -> Option<Arc<RenderImage>> {
        match self.state.lock().window_snapshots.get(host_id)?.get(window_id)? {
            CachedWindowSnapshot::Ready(image) => Some(image.clone()),
            CachedWindowSnapshot::Missing { .. } => None,
        }
    }

    pub(crate) fn clear_host_snapshots(&self, host_id: &str) -> u64 {
        let mut st = self.state.lock();
        let generation = st.snapshot_gen.entry(host_id.to_string()).or_insert(0);
        *generation = generation.wrapping_add(1);
        let next = *generation;
        st.snapshot_in_flight.remove(host_id);
        if let Some(snaps) = st.window_snapshots.remove(host_id) {
            st.retired_images
                .extend(snaps.into_values().filter_map(CachedWindowSnapshot::into_image));
        }
        next
    }

    /// Clears cached live catalog entries, in-flight launch status, and window
    /// snapshots when a Host goes offline, while preserving persisted favorites.
    pub(crate) fn clear_host_live_catalog(&self, host_id: &str) {
        let mut st = self.state.lock();
        st.inventories.remove(host_id);
        st.catalog_failures.remove(host_id);
        st.catalog_retry_after.remove(host_id);
        st.favorite_launches.remove(host_id);
        let generation = st.snapshot_gen.entry(host_id.to_string()).or_insert(0);
        *generation = generation.wrapping_add(1);
        st.snapshot_in_flight.remove(host_id);
        if let Some(snaps) = st.window_snapshots.remove(host_id) {
            st.retired_images
                .extend(snaps.into_values().filter_map(CachedWindowSnapshot::into_image));
        }
    }

    pub(crate) fn prune_closed_window_snapshots(&self, host_id: &str, windows: &[RemoteWindowInfo]) {
        let live: HashSet<&str> = windows.iter().map(|w| w.window_id.as_str()).collect();
        let mut st = self.state.lock();
        let mut retired = Vec::new();
        if let Some(snaps) = st.window_snapshots.get_mut(host_id) {
            snaps.retain(|wid, entry| {
                if live.contains(wid.as_str()) {
                    true
                } else {
                    if let Some(image) = entry.take_image() {
                        retired.push(image);
                    }
                    false
                }
            });
        }
        st.retired_images.extend(retired);
    }

    /// Returns up to `REMOTE_APP_MAX_SNAPSHOT_WINDOWS` attachable, non-minimized
    /// windows that need a snapshot (never captured yet, or past retry backoff),
    /// reserving the single per-host in-flight fetch slot for the current generation.
    pub(crate) fn begin_snapshot_fetch(
        &self,
        host_id: &str,
        windows: &[RemoteWindowInfo],
    ) -> Option<(u64, Vec<String>)> {
        self.begin_snapshot_fetch_at(host_id, windows, Instant::now())
    }

    pub(crate) fn begin_snapshot_fetch_at(
        &self,
        host_id: &str,
        windows: &[RemoteWindowInfo],
        now: Instant,
    ) -> Option<(u64, Vec<String>)> {
        let mut st = self.state.lock();
        if st.snapshot_in_flight.contains_key(host_id) {
            return None;
        }
        let cached = st.window_snapshots.get(host_id);
        let mut needed = Vec::new();
        for win in windows {
            if needed.len() >= REMOTE_APP_MAX_SNAPSHOT_WINDOWS {
                break;
            }
            if !win.attachable || win.minimized || win.protected || win.elevated {
                continue;
            }
            if let Some(entry) = cached.and_then(|m| m.get(&win.window_id)) {
                match entry {
                    CachedWindowSnapshot::Ready(_) => continue,
                    CachedWindowSnapshot::Missing { retry_after, .. } if now < *retry_after => {
                        continue;
                    }
                    CachedWindowSnapshot::Missing { .. } => {}
                }
            }
            needed.push(win.window_id.clone());
        }
        if needed.is_empty() {
            return None;
        }
        let generation = *st.snapshot_gen.entry(host_id.to_string()).or_insert(0);
        st.snapshot_in_flight.insert(host_id.to_string(), generation);
        Some((generation, needed))
    }

    pub(crate) fn finish_snapshot_fetch(
        &self,
        host_id: &str,
        generation: u64,
        requested_ids: &[String],
        snapshots: HashMap<String, Option<Arc<RenderImage>>>,
    ) -> bool {
        self.finish_snapshot_fetch_at(host_id, generation, requested_ids, snapshots, Instant::now())
    }

    pub(crate) fn finish_snapshot_fetch_at(
        &self,
        host_id: &str,
        generation: u64,
        requested_ids: &[String],
        mut snapshots: HashMap<String, Option<Arc<RenderImage>>>,
        now: Instant,
    ) -> bool {
        let mut st = self.state.lock();
        // Only clear the in-flight marker if it still belongs to THIS generation;
        // a late reply after `clear_host_snapshots` must never clear a newer fetch.
        if st.snapshot_in_flight.get(host_id).copied() == Some(generation) {
            st.snapshot_in_flight.remove(host_id);
        }
        let current_gen = st.snapshot_gen.get(host_id).copied().unwrap_or(0);
        if current_gen != generation {
            st.retired_images.extend(snapshots.into_values().flatten());
            return false;
        }
        let mut retired = Vec::new();
        let entry = st.window_snapshots.entry(host_id.to_string()).or_default();
        for wid in requested_ids {
            match snapshots.remove(wid).flatten() {
                Some(img) => {
                    if let Some(old) = entry
                        .insert(wid.clone(), CachedWindowSnapshot::Ready(img))
                        .and_then(CachedWindowSnapshot::into_image)
                    {
                        retired.push(old);
                    }
                }
                None => {
                    let prev_attempts = match entry.get(wid) {
                        Some(CachedWindowSnapshot::Missing { attempts, .. }) => *attempts,
                        _ => 0,
                    };
                    let attempts = prev_attempts.saturating_add(1);
                    let retry_after = now + snapshot_retry_backoff(attempts);
                    if let Some(old) = entry
                        .insert(
                            wid.clone(),
                            CachedWindowSnapshot::Missing {
                                retry_after,
                                attempts,
                            },
                        )
                        .and_then(CachedWindowSnapshot::into_image)
                    {
                        retired.push(old);
                    }
                }
            }
        }
        for (wid, img) in snapshots {
            if let Some(img) = img
                && let Some(old) = entry
                    .insert(wid, CachedWindowSnapshot::Ready(img))
                    .and_then(CachedWindowSnapshot::into_image)
            {
                retired.push(old);
            }
        }
        st.retired_images.extend(retired);
        true
    }

    #[must_use]
    pub(crate) fn drop_retired_images(&self, cx: &mut gpui_kit::App) -> bool {
        let retired: Vec<Arc<RenderImage>> = {
            let mut st = self.state.lock();
            st.retired_images.drain(..).collect()
        };
        let any = !retired.is_empty();
        for image in retired {
            cx.drop_image(image, None);
        }
        any
    }

    pub(crate) fn favorite_launch_states(&self, host_id: &str) -> HashMap<String, FavoriteLaunchState> {
        self.state
            .lock()
            .favorite_launches
            .get(host_id)
            .cloned()
            .unwrap_or_default()
    }

    /// Transitions `(host_id, app_id)` to `Launching` unless it is already launching.
    pub(crate) fn begin_favorite_launch(
        &self,
        host_id: &str,
        app_id: &str,
        click_count: usize,
    ) -> bool {
        if !self.accept_panel_launch(host_id, app_id, click_count) {
            return false;
        }
        let mut st = self.state.lock();
        let host_map = st.favorite_launches.entry(host_id.to_string()).or_default();
        if matches!(host_map.get(app_id), Some(FavoriteLaunchState::Launching)) {
            return false;
        }
        host_map.insert(app_id.to_string(), FavoriteLaunchState::Launching);
        true
    }

    pub(crate) fn finish_favorite_launch(
        &self,
        host_id: &str,
        app_id: &str,
        error: Option<String>,
    ) {
        let mut st = self.state.lock();
        let host_map = st.favorite_launches.entry(host_id.to_string()).or_default();
        match error {
            Some(reason) => {
                host_map.insert(app_id.to_string(), FavoriteLaunchState::Failed(reason));
            }
            None => {
                host_map.remove(app_id);
            }
        }
    }

    pub(crate) fn clear_favorite_launches_for_running(
        &self,
        host_id: &str,
        windows: &[RemoteWindowInfo],
    ) {
        let mut st = self.state.lock();
        let Some(host_map) = st.favorite_launches.get_mut(host_id) else {
            return;
        };
        for win in windows {
            if let Some(app_id) = &win.app_id {
                host_map.remove(app_id);
            }
        }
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
            st.favorite_launches.remove(host_id);
            let generation = st.snapshot_gen.entry(host_id.to_string()).or_insert(0);
            *generation = generation.wrapping_add(1);
            st.snapshot_in_flight.remove(host_id);
            if let Some(snaps) = st.window_snapshots.remove(host_id) {
                st.retired_images
                    .extend(snaps.into_values().filter_map(CachedWindowSnapshot::into_image));
            }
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
            supports_app_snapshots: true,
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

    #[test]
    fn preview_tiles_order_favorites_deduplicate_running_and_group_multi_window() {
        let make_app = |id: &str, name: &str, launchable: bool| RemoteAppEntry {
            app_id: id.into(),
            name: name.into(),
            publisher: None,
            category: None,
            launchable,
        };
        let make_win = |wid: &str, app_id: Option<&str>, name: &str| RemoteWindowInfo {
            window_id: wid.into(),
            app_id: app_id.map(str::to_string),
            app_name: name.into(),
            title: format!("{name} - {wid}"),
            ..window(name, name)
        };

        let inv = RemoteAppInventory {
            host_id: "h1".into(),
            apps: vec![
                make_app("app:notes", "Notes", true),
                make_app("app:code", "VS Code", true),
                make_app("app:calc", "Calculator", true),
                make_app("app:browser", "Browser", true),
            ],
            windows: vec![
                make_win("win:other", Some("app:browser"), "Browser"),
                make_win("win:code1", Some("app:code"), "VS Code"),
                make_win("win:unmatched", None, "SystemUtility"),
                make_win("win:code2", Some("app:code"), "VS Code"),
            ],
            supports_process_audio: true,
            supports_app_snapshots: true,
            refreshed_at: Instant::now(),
        };

        let favorites = vec![
            FavoriteApp { app_id: "app:notes".into(), name: "Notes".into() },
            FavoriteApp { app_id: "app:code".into(), name: "VS Code".into() },
            FavoriteApp { app_id: "app:gone".into(), name: "Removed App".into() },
        ];
        let mut launch_states = HashMap::new();
        launch_states.insert(
            "app:notes".into(),
            FavoriteLaunchState::Failed("launch timed out".into()),
        );

        let tiles = build_preview_tiles("h1", &favorites, Some(&inv), &[], &launch_states);
        assert_eq!(tiles.len(), 6);

        // 1. Stopped favorite `app:notes` with failure state.
        assert!(matches!(
            &tiles[0],
            PreviewTile::FavoriteStopped {
                app_id,
                unavailable: false,
                launch_state: FavoriteLaunchState::Failed(_),
                ..
            } if app_id == "app:notes"
        ));
        // 2 & 3. Running favorite `app:code` replaces launch tile with BOTH windows consecutively.
        assert!(matches!(
            &tiles[1],
            PreviewTile::RunningWindow { window, is_favorite: true, catalog_app_id: Some(id), .. }
                if window.window_id == "win:code1" && id == "app:code"
        ));
        assert!(matches!(
            &tiles[2],
            PreviewTile::RunningWindow { window, is_favorite: true, catalog_app_id: Some(id), .. }
                if window.window_id == "win:code2" && id == "app:code"
        ));
        // 4. Uninstalled favorite `app:gone` shows unavailable, still removable.
        assert!(matches!(
            &tiles[3],
            PreviewTile::FavoriteStopped { app_id, name, unavailable: true, .. }
                if app_id == "app:gone" && name == "Removed App"
        ));
        // 5. Other running window with matching catalog entry gets catalog_app_id.
        assert!(matches!(
            &tiles[4],
            PreviewTile::RunningWindow { window, is_favorite: false, catalog_app_id: Some(id), .. }
                if window.window_id == "win:other" && id == "app:browser"
        ));
        // 6. Running window without catalog match gets `catalog_app_id: None` (no star).
        assert!(matches!(
            &tiles[5],
            PreviewTile::RunningWindow { window, is_favorite: false, catalog_app_id: None, .. }
                if window.window_id == "win:unmatched"
        ));

        // When catalog failed to load (`inventory: None`), favorites are preserved and not marked uninstalled.
        let offline_tiles = build_preview_tiles("h1", &favorites, None, &[], &HashMap::new());
        assert_eq!(offline_tiles.len(), 3);
        assert!(offline_tiles.iter().all(|t| matches!(
            t,
            PreviewTile::FavoriteStopped { unavailable: false, .. }
        )));

        // Launcher sorts favorites first in favorite order and filters by name.
        let sorted = sorted_launcher_apps(&inv.apps, &favorites, "");
        let ids: Vec<&str> = sorted.iter().map(|(a, _)| a.app_id.as_str()).collect();
        assert_eq!(ids, vec!["app:notes", "app:code", "app:calc", "app:browser"]);
        let filtered = sorted_launcher_apps(&inv.apps, &favorites, "code");
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].0.app_id, "app:code");
        assert!(filtered[0].1);
    }

    #[test]
    fn favorite_launch_state_coalesces_and_recovers_on_retry() {
        let manager = test_manager();
        assert!(manager.begin_favorite_launch("h1", "app:notes", 1));
        assert!(!manager.begin_favorite_launch("h1", "app:notes", 1), "blocked while launching");
        assert_eq!(
            manager.favorite_launch_states("h1").get("app:notes"),
            Some(&FavoriteLaunchState::Launching)
        );
        manager.finish_favorite_launch("h1", "app:notes", Some("timeout".into()));
        assert_eq!(
            manager.favorite_launch_states("h1").get("app:notes"),
            Some(&FavoriteLaunchState::Failed("timeout".into()))
        );
        // Retry succeeds cleanly.
        assert!(manager.begin_favorite_launch("h1", "app:notes", 1));
        manager.finish_favorite_launch("h1", "app:notes", None);
        assert!(!manager.favorite_launch_states("h1").contains_key("app:notes"));
    }

    #[test]
    fn missing_window_snapshot_backs_off_then_retries_and_upgrades_to_ready() {
        let manager = test_manager();
        let win = window("Editor", "VS Code");
        let wins = vec![win.clone()];
        let t0 = Instant::now();

        let (gen0, ids0) = manager.begin_snapshot_fetch_at("h1", &wins, t0).unwrap();
        assert_eq!(ids0, vec![win.window_id.clone()]);
        // Transient miss (e.g. locked screen / timeout -> None).
        assert!(manager.finish_snapshot_fetch_at(
            "h1",
            gen0,
            &ids0,
            HashMap::from([(win.window_id.clone(), None)]),
            t0,
        ));
        assert!(manager.window_snapshot("h1", &win.window_id).is_none());

        // Before 15s backoff elapses, must NOT retry every poll.
        assert!(
            manager
                .begin_snapshot_fetch_at("h1", &wins, t0 + Duration::from_secs(14))
                .is_none()
        );
        // Once 15s backoff elapses, retries cleanly and upgrades to Ready.
        let (gen1, ids1) = manager
            .begin_snapshot_fetch_at("h1", &wins, t0 + Duration::from_secs(15))
            .unwrap();
        assert_eq!(ids1, vec![win.window_id.clone()]);
        let img = Arc::new(RenderImage::new([image::Frame::new(image::RgbaImage::new(
            2, 2,
        ))]));
        assert!(manager.finish_snapshot_fetch_at(
            "h1",
            gen1,
            &ids1,
            HashMap::from([(win.window_id.clone(), Some(img))]),
            t0 + Duration::from_secs(15),
        ));
        assert!(manager.window_snapshot("h1", &win.window_id).is_some());
        // Ready snapshot is cached and never re-fetched automatically.
        assert!(
            manager
                .begin_snapshot_fetch_at("h1", &wins, t0 + Duration::from_secs(600))
                .is_none()
        );
    }

    #[test]
    fn late_snapshot_reply_does_not_clear_newer_in_flight_generation() {
        let manager = test_manager();
        let win = window("Editor", "VS Code");
        let wins = vec![win.clone()];
        let t0 = Instant::now();

        let (old_gen, old_ids) = manager.begin_snapshot_fetch_at("h1", &wins, t0).unwrap();
        let new_gen = manager.clear_host_snapshots("h1");
        assert_ne!(old_gen, new_gen);
        let (started_gen, new_ids) = manager.begin_snapshot_fetch_at("h1", &wins, t0).unwrap();
        assert_eq!(started_gen, new_gen);

        // Late reply from `old_gen` arrives while `new_gen` is still in flight.
        let stale_img = Arc::new(RenderImage::new([image::Frame::new(image::RgbaImage::new(
            2, 2,
        ))]));
        assert!(!manager.finish_snapshot_fetch_at(
            "h1",
            old_gen,
            &old_ids,
            HashMap::from([(win.window_id.clone(), Some(stale_img))]),
            t0,
        ));
        // `new_gen` MUST still hold the in-flight slot so no duplicate fetch can start.
        assert!(
            manager.begin_snapshot_fetch_at("h1", &wins, t0).is_none(),
            "late reply from old generation must not clear newer in-flight marker"
        );
        assert!(manager.window_snapshot("h1", &win.window_id).is_none());

        // Now `new_gen` finishes cleanly and publishes its image.
        let fresh_img = Arc::new(RenderImage::new([image::Frame::new(image::RgbaImage::new(
            2, 2,
        ))]));
        assert!(manager.finish_snapshot_fetch_at(
            "h1",
            new_gen,
            &new_ids,
            HashMap::from([(win.window_id.clone(), Some(fresh_img))]),
            t0,
        ));
        assert!(manager.window_snapshot("h1", &win.window_id).is_some());
    }

    #[test]
    fn running_window_tile_label_and_tooltip_distinguish_multiple_windows() {
        let single = window("DeskPane — Visual Studio Code", "Visual Studio Code");
        assert_eq!(running_window_tile_label(&single, 1, 1), "Visual Studio Code");
        assert_eq!(running_window_tooltip(&single), "DeskPane — Visual Studio Code");

        // Multiple windows with trailing app name keep the unique document prefix first.
        let w1 = window("DeskPane — Visual Studio Code", "Visual Studio Code");
        let w2 = window("settings.json — Visual Studio Code", "Visual Studio Code");
        assert_eq!(
            running_window_tile_label(&w1, 2, 1),
            "DeskPane — Visual Studio Code"
        );
        assert_eq!(
            running_window_tile_label(&w2, 2, 2),
            "settings.json — Visual Studio Code"
        );

        // Multiple windows with leading app name flip unique suffix first so it won't truncate.
        let leading = window("Notepad - todo.txt", "Notepad");
        assert_eq!(running_window_tile_label(&leading, 2, 1), "todo.txt · Notepad");

        // Multiple windows with identical/empty titles get numbered labels.
        let plain = window("Terminal", "Terminal");
        assert_eq!(running_window_tile_label(&plain, 2, 1), "Terminal #1");
        assert_eq!(running_window_tile_label(&plain, 2, 2), "Terminal #2");

        // Restricted and minimized windows include both title and specific reason in tooltip.
        let mut elevated = window("Task Manager", "Task Manager");
        elevated.elevated = true;
        elevated.attachable = false;
        elevated.unavailable_reason = Some("deskpane:app_window_elevated".into());
        assert_eq!(
            running_window_tooltip(&elevated),
            format!("Task Manager · {}", deskpane_i18n::app_window_elevated())
        );

        let mut protected = window("Private Stream", "VideoPlayer");
        protected.protected = true;
        protected.attachable = false;
        assert_eq!(
            running_window_tooltip(&protected),
            format!(
                "Private Stream — VideoPlayer · {}",
                deskpane_i18n::app_window_protected()
            )
        );

        let mut minimized = window("Design.fig", "Figma");
        minimized.minimized = true;
        assert_eq!(
            running_window_tooltip(&minimized),
            format!("Design.fig — Figma · {}", deskpane_i18n::app_window_minimized())
        );
    }

    #[test]
    fn clear_host_live_catalog_drops_stale_windows_and_snapshots_while_keeping_favorites() {
        let dir = tempfile::tempdir().unwrap();
        let (bridge, _, _, _) = crate::bridge::NativeBridge::decode_only();
        let manager = Arc::new(RemoteAppManager::with_favorites(
            Arc::new(bridge),
            RemoteAppFavoritesStore::new(dir.path().join("favorites.json")),
        ));
        let host = test_host("offline-host");
        assert!(
            manager
                .favorites()
                .toggle_favorite_named(&host.host_id, "app:calc", "Calculator")
        );
        let req = manager.begin_catalog(&host, "mac");
        assert!(manager.finish_catalog(&req, &Ok(test_inventory(&host.host_id))));
        let win = window("Editor", "VS Code");
        let (gen1, ids1) = manager
            .begin_snapshot_fetch_at(&host.host_id, std::slice::from_ref(&win), Instant::now())
            .unwrap();
        let img = Arc::new(RenderImage::new([image::Frame::new(image::RgbaImage::new(
            2, 2,
        ))]));
        assert!(manager.finish_snapshot_fetch_at(
            &host.host_id,
            gen1,
            &ids1,
            HashMap::from([(win.window_id.clone(), Some(img))]),
            Instant::now(),
        ));
        assert!(manager.cached_inventory(&host.host_id).is_some());
        assert!(manager.window_snapshot(&host.host_id, &win.window_id).is_some());

        manager.clear_host_live_catalog(&host.host_id);

        assert!(manager.cached_inventory(&host.host_id).is_none());
        assert!(matches!(
            manager.catalog_state(&host, "mac"),
            RemoteAppCatalogState::Idle
        ));
        assert!(manager.window_snapshot(&host.host_id, &win.window_id).is_none());
        assert!(
            manager.favorites().is_favorite(&host.host_id, "app:calc"),
            "going offline must preserve persisted favorites"
        );
    }
}
