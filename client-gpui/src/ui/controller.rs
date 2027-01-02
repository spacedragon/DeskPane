use deskpane_i18n as tr;
actions!(deskpane, [QuitApp]);
mod device;
mod host_update;
mod gamepad;
mod clipboard_access;
mod images;
#[cfg(test)]
mod paste_tests;
mod pairings;
mod online_preview;
mod power;
use power::PendingPowerOffs;
mod preview;
mod virtual_display_log;
pub(in crate::ui) mod visits;
#[cfg(all(test, target_os = "macos"))]
#[path = "controller/tests/remote_clipboard_tests.rs"]
mod remote_clipboard_tests;
#[cfg(all(test, target_os = "macos"))]
#[path = "controller/tests/handed_over_host_tests.rs"]
mod handed_over_host_tests;
use super::preferences::Surface;
use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use async_channel::{Receiver, Sender};
use deskpane_protocol::{
    AUDIO_CHANNELS, AUDIO_FRAME_DURATION_MS, AUDIO_SAMPLE_RATE_HZ, AppScene, AudioCodec,
    AudioStreamState, BROADCAST_STREAM_ID, CaptureTarget, ClipboardUpdate, DisplayInfo, MessageBody, PowerAction, RequestIdr,
    Scene, SelectDisplay, StartAudioStream, StartStream, StopAudioStream, StopStream, StreamCursorMode, VideoChroma, VideoCodec,
    VideoPolicy, VideoStreamState, WireMessage,
};
use gpui_kit::*;

use super::stream::{Request, VideoAction};
use crate::bridge::{
    AudioSnapshot, BridgeEvent, ClipboardAccess, ClipboardText, IncomingFrame, NativeBridge, PendingImage, PixelBuffer,
    PreparedImage, Unreadable, SharedBridgeState, VideoDeviceInfo, VideoSignalSnapshot, format_fourcc,
};
use crate::sync::{
    AvSyncEngine, AvSyncSnapshot, EffectiveSyncMode, ModeClassifier, SyncModePolicy,
    VideoPacingQueue,
};
use crate::model::frame_rate::{DEFAULT_HZ, FrameRate, HostLimits};
use crate::model::clipboard::{ClipboardSyncController, LocalClipboard, News};
use crate::model::clipboard_owner::{ClipboardOwner, Held};
use crate::model::file_clipboard::{Fetch, Upload};
use crate::model::paste::{self, Paste, Settled, Undelivered};
use crate::model::input::InputSessionController;
use crate::model::state::{
    ClipboardSyncState, ControlState, CursorMode, CursorPresentationState, CursorVisibilityTracker,
    FullscreenChromeState, HostConnectedVideoAction, HostLink, LocalCursorAppearance,
    LocalSelectAction,
    NETWORK_VIDEO_DEVICE_ID, NetworkSelectAction, NetworkVideoAvailability, ScaleMode,
    SessionCommand, SessionLifecycle, TransportKind, VideoSignal, VideoSourcePreference,
    VideoSourceRouter, resolve_display_selection_on_connect, resolve_network_video_availability,
};
pub use crate::model::state::should_auto_select_network_video;
use crate::model::store::{
    ClientPrefsData, ClientPrefsStore, ClientStoreData, NetworkAudioQuality, PairedHostRecord,
    PairingStore, SessionHistoryEntry, SessionHistoryStore,
};
use crate::model::pairings::{Change, Pairings};
use crate::transport::{
    HostClientEvent, HostSessionClient, ImageProblem, PairOutcome,
    client::{Opening, TextStop},
};
use clipboard_access::{Access, AccessState, GuardedClipboard, TextEvents};
use images::{Sent, SessionImages};

#[derive(Debug, Clone)]
pub struct AppNotice {
    pub level: NoticeLevel,
    pub message: String,
    pub created_at: Instant,
    control_wait: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoticeLevel {
    Info,
    Success,
    Warning,
    Error,
}

// Capabilities are negotiated per connection. A saved preference or a later
// control-resumed event cannot grant a capability missing from Welcome.
#[derive(Clone, Copy, Default)]
pub(super) struct DesktopAccess {
    pub available: bool,
    pub frosted_preview: bool,
    pub input: bool,
    pub clipboard: bool,
}

impl DesktopAccess {
    fn negotiated(caps: &deskpane_protocol::Capabilities, has_display: bool) -> Self {
        // Without any display, the Host can still add a virtual one.
        if !has_display && !caps.virtual_display {
            return Self::default();
        }
        Self {
            available: true,
            frosted_preview: caps.frosted_preview,
            input: caps.keyboard && caps.mouse_absolute,
            clipboard: caps.clipboard_text,
        }
    }

    fn input_enabled(self, control_enabled: bool) -> bool {
        self.input && control_enabled
    }
}

pub struct ActiveVideoFrame {
    pub decoded_size: (u32, u32),
    pub pixel_buffer: PixelBuffer,
    pub sequence: u64,
    pub width: u32,
    pub height: u32,
    pub pixel_format: u32,
    pub has_iosurface: bool,
    pub capture_to_ui_us: u64,
    /// Unwrapped 64-bit Host QPC microsecond timestamp (`0` = unknown/unavailable).
    pub pts_us: u64,
    /// Actual Media-mode pacing hold delay applied to this frame before presentation (ms).
    pub hold_ms: f64,
}

pub struct LanguageChanged;
impl EventEmitter<LanguageChanged> for AppController {}

// The Host ID may only become known when approval arrives. An older
// request cannot restore a pairing removed while it was waiting.
struct PendingPair {
    address: String,
    removed: HashSet<String>,
}

impl PendingPair {
    fn new(address: String) -> Self {
        Self {
            address,
            removed: HashSet::new(),
        }
    }

    fn target_for(self, host_id: &str) -> Option<String> {
        (!self.removed.contains(host_id)).then_some(self.address)
    }
}

/// The app has tried to remove a pairing.
pub struct Unpaired {
    pub host_id: String,
    pub saved: bool,
}
impl EventEmitter<Unpaired> for AppController {}

/// Shared with one window so a native restore can invalidate both the
/// global owner and that window's cached hover and hide decision.
#[derive(Default)]
pub(super) struct RemoteCursor {
    pub over_frame: Cell<bool>,
    pub hidden: Cell<bool>,
    awaiting_motion: Cell<bool>,
}

impl RemoteCursor {
    pub(super) fn invalidate(&self) {
        self.hidden.set(false);
        self.over_frame.set(false);
        self.awaiting_motion.set(true);
    }

    pub fn hover(&self, over: bool) {
        self.over_frame.set(over && !self.awaiting_motion.get());
    }

    pub fn moved_inside(&self) -> bool {
        self.awaiting_motion.set(false);
        !self.over_frame.replace(true)
    }
}

// Selection can change independently of an open desktop.
#[derive(Debug, PartialEq, Eq)]
enum DesktopAfterUnpair {
    Exit,
    RefreshStandby,
    Keep,
}

/// A display change replaces the Host's capture, which ends its audio.
/// The previous request must be discarded and a fresh one started
/// whenever the Host supports audio and the user has not muted it,
/// regardless of whether the old request still looks active.
fn restart_audio_after_display_change(host_supports_audio_stream: bool, muted: bool) -> bool {
    host_supports_audio_stream && !muted
}

/// Every network-audio start funnels through here: a muted or
/// suspended session never starts a stream, whatever the caller
/// asked for.
fn start_audio_allowed(host_supports_audio_stream: bool, muted: bool, suspended: bool) -> bool {
    host_supports_audio_stream && !muted && !suspended
}

fn desktop_after_unpair(
    removed: &str,
    selected: bool,
    session_open: bool,
    media_host: Option<&str>,
) -> DesktopAfterUnpair {
    match (session_open, media_host) {
        (true, Some(id)) if id == removed => DesktopAfterUnpair::Exit,
        (false, _) if selected => DesktopAfterUnpair::RefreshStandby,
        _ => DesktopAfterUnpair::Keep,
    }
}

fn close_host_windows<const N: usize>(
    host_id: &str,
    windows: [&mut HashMap<String, AnyWindowHandle>; N],
    cx: &mut App,
) {
    for group in windows {
        if let Some(handle) = group.remove(host_id) {
            let _ = handle.update(cx, |_, window, _| window.remove_window());
        }
    }
}

/// Session ids of retained remote-app windows owned by `host_id`, including
/// disconnected views whose sessions have already left the manager.
fn retained_window_session_ids(
    host_id: &str,
    window_hosts: &HashMap<String, String>,
) -> Vec<String> {
    window_hosts
        .iter()
        .filter(|(_, owner)| owner.as_str() == host_id)
        .map(|(session_id, _)| session_id.clone())
        .collect()
}

/// Remove a remote-app window's tracking entries (live or retained).
fn remove_remote_app_window_tracking(
    controller: &mut AppController,
    session_id: &str,
) {
    controller.remote_app_windows.remove(session_id);
    controller.remote_app_window_hosts.remove(session_id);
}

pub fn sync_component_locale() {
    gpui_kit::component::set_locale(match tr::current() {
        tr::Language::English => "en",
        tr::Language::Simplified => "zh-CN",
        tr::Language::Traditional => "zh-TW",
    });
}

/// Central shared GPUI entity coordinating video capture, CoreAudio passthrough,
/// TLS 1.3 Host session, input/clipboard/cursor controllers, and persistence across
/// both the Main Window and the Remote Session Window.
pub struct AppController {
    pub bridge: Arc<NativeBridge>,
    pub shared_video: Arc<SharedBridgeState>,
    pub host_client: Arc<HostSessionClient>,
    pub mcp: Arc<crate::mcp::McpService>,
    mcp_desktop_pairing: Option<uuid::Uuid>,
    mcp_ui_digest: (u64, usize, usize, u64, u64),
    pub(crate) pairings: Arc<Pairings>,
    _pairing_task: Task<()>,
    #[cfg(all(test, target_os = "macos"))]
    written: Receiver<crate::model::pairings::Written>,
    /// The app ends. Quitting again asks what to do if it takes long.
    quitting: Option<async_channel::Sender<super::quit_window::Answer>>,
    pub history_store: SessionHistoryStore,
    pub prefs_store: Arc<ClientPrefsStore>,
    pub(super) main_notice: Option<&'static str>,
    prefs: ClientPrefsData,
    pub updates: Entity<super::updates::Updater>,
    media_host_id: Option<String>,
    pub host_video_policy: bool,
    pub host_limits: HostLimits,
    /// Refresh rate of the display that shows the session window.
    display_hz: u32,
    /// Whether `display_hz` came from a reported interval. When false,
    /// the display-link range is cleared instead of guessing 60 Hz.
    display_hz_known: bool,
    /// The synchronized pacing queue transitioned from empty to
    /// nonempty since the last `notify_ui`. Consumed by `notify_ui` to
    /// force a render, so a held frame is not stranded behind the
    /// 100 ms notification suppression after an idle tick.
    pacer_restarted: bool,
    /// The connected Host detects scenes. Otherwise Auto uses local signals.
    pub host_scene: bool,
    /// Foreground application on the Host, while its rule can be edited.
    pub app_scene: Option<AppScene>,
    /// The Host can add a dedicated display for this visit.
    pub host_virtual_display: bool,
    /// Both peers probed and negotiated Office 4:4:4 HEVC support for this session.
    pub host_office_chroma_444: bool,
    /// The Host negotiated `Capabilities::local_synced_cursor` for this session.
    /// Only then may a non-game stream request `StreamCursorMode::LocalSynced`.
    pub host_local_synced_cursor: bool,
    /// Last cursor mode accepted by the outbound queue for the network stream.
    stream_cursor_mode: Option<StreamCursorMode>,
    remote_cursor_owner: Option<Rc<RemoteCursor>>,
    /// Last report about that display.
    pub virtual_display: Option<deskpane_protocol::VirtualDisplayStatus>,
    /// The display ID this client last followed, which Windows can change.
    followed_virtual_id: Option<String>,
    /// Display ID reported by VirtualDisplayStatus before DisplayState lists it.
    pending_follow_virtual_id: Option<String>,
    /// Tracks per-connection automatic virtual display activation and mid-session
    /// headless recovery while respecting manual removal.
    vd_auto_apply: crate::model::virtual_display::AutoApply,
    vd_log: virtual_display_log::SessionLog,
    /// This end and the Host each confirm that the current path is a LAN path.
    local_pcm: bool,
    remote_pcm: bool,
    audio_stream_id: u16,
    requested_audio: Option<(AudioCodec, u32)>,
    /// Format reported by the Host for the running stream.
    pub actual_audio: Option<String>,

    /// What `pairings` shows, renewed after each change.
    pub store_data: ClientStoreData,
    pub selected_host_id: Option<String>,
    pub session_history: Vec<SessionHistoryEntry>,

    // Video state
    pub video_router: VideoSourceRouter,
    pub video_devices: Vec<VideoDeviceInfo>,
    pub video_signal: VideoSignal,
    pub current_frame: Option<ActiveVideoFrame>,
    preview: preview::Preview,
    previews: online_preview::OnlinePreviews,
    picture_cleanup: crate::model::last_picture::Cleanup,
    pub received_frames: u64,
    pub presented_frames: u64,
    pub dropped_frames: u64,
    pub capture_fps: f64,
    pub render_fps: f64,
    render_fps_start: Instant,
    render_fps_frames: u64,

    // Network video & audio stream state (stream_id = 0 for video; a new ID for every audio start)
    pub host_supports_video_stream: bool,
    pub host_supports_audio_stream: bool,
    /// Last negotiated `power` capability, by Host ID. Absent until a
    /// connection has reported it, which is what keeps old Hosts hidden.
    pub power_capable_by_host: std::collections::HashMap<String, bool>,
    /// Accepted power requests whose disconnect has not been seen yet,
    /// bound to a pairing and connection generation and expiring. See
    /// `controller/power.rs`.
    pending_power_off: PendingPowerOffs,
    pub network_video_codec: Option<VideoCodec>,
    pub network_video_encoder: Option<String>,
    pub network_video_chroma: Option<VideoChroma>,
    pub network_video_chroma_reason: Option<String>,
    pub chroma_runtime_fallback: bool,
    pub network_video_encoder_diagnostics: Option<deskpane_protocol::VideoEncoderDiagnostics>,
    pub network_video_bitrate_mbps: f64,
    pub network_video_status_note: Option<String>,
    pub(super) stream: super::stream::Stream,
    pub av_sync: Arc<parking_lot::Mutex<AvSyncEngine>>,
    pub mode_classifier: ModeClassifier,
    pub sync_snapshot: AvSyncSnapshot,
    video_pacer: VideoPacingQueue<IncomingFrame>,
    last_applied_audio_extra_ms: f64,
    pub network_audio_status_note: Option<String>,
    input_since: Instant,

    // Audio state (CoreAudio AUHAL)
    pub audio_snapshot: AudioSnapshot,

    // Host & remote control state (strictly decoupled from video_signal!)
    pub lifecycle: SessionLifecycle,
    pub host_control_enabled: bool,
    pub(super) host_control_paused: bool,
    pub(super) desktop_access: DesktopAccess,
    pub remote_displays: Vec<DisplayInfo>,
    pub cached_displays_by_host: HashMap<String, Vec<DisplayInfo>>,
    pub selected_display_id: Option<String>,
    pub last_connect_error: Option<(String, String)>,
    pub input_controller: InputSessionController,
    pub clipboard_controller: ClipboardSyncController,
    pub file_clipboard_controller: crate::model::file_clipboard::FileClipboardController,
    pub clipboard_state: ClipboardSyncState,
    access: AccessState,
    clipboard_owner: ClipboardOwner,
    images: SessionImages,
    local_clipboard: Box<dyn LocalClipboard>,
    pub cursor_state: CursorPresentationState,

    // Session UX state
    pub main_window: Option<AnyWindowHandle>,
    pub session_window: Option<AnyWindowHandle>,
    pub(super) awaiting_desktop: bool,
    pub terminal_windows: HashMap<String, AnyWindowHandle>,
    pub file_transfer_windows: HashMap<String, AnyWindowHandle>,
    pub remote_app_manager: Arc<crate::remote_app::RemoteAppManager>,
    pub remote_app_windows: HashMap<String, AnyWindowHandle>,
    /// Retained remote-app windows by session, recording the owning host.
    /// A disconnected view stays alive (error banner) after its session is
    /// removed from the manager, so unpairing must close it via this map.
    pub remote_app_window_hosts: HashMap<String, String>,
    file_transfer_views: HashMap<String, WeakEntity<super::file_transfer::FileTransferWorkspaceView>>,
    pub video_pressure: deskpane_host::file_transfer::VideoQueuePressure,
    pub(super) desktop_used: Instant,
    pub session_started_at: Option<Instant>,
    pub session_mode_was_control: bool,
    // Only a temporary keyboard release allows click-to-resume. Explicit
    // watch mode requires a separate, deliberate control action.
    pub(super) resume_on_canvas_click: bool,
    pub fullscreen_chrome: FullscreenChromeState,
    pub hud_visible: bool,
    pub(super) status_open: bool,
    pub scale_mode: ScaleMode,
    pub brightness: f32,
    pub forward_system_shortcuts: bool,
    pub relative_mouse_mode: bool,
    host_update: host_update::Remote,
    pub auto_reconnect: bool,
    pub release_hint_until: Option<Instant>,
    pub session_toast: Option<AppNotice>,

    // Pairing state
    pub pairing_in_progress: bool,
    pub pairing_status: Option<Result<String, String>>,
    pub(super) pair_generation: u64,
    pending_pair_target: Option<PendingPair>,
    codes: crate::transport::code::Codes,
    /// Why the last exchange with a code failed.
    pub(super) code_failure: Option<crate::transport::code::Failure>,
    /// The attempt that is repeated now, and when its result was first lost.
    retried: Option<(deskpane_code::Attempt, Option<SystemTime>)>,
    unfinished: visits::Unfinished,

    // Temporary visits, and who else has the desktop
    visits: Vec<visits::Visit>,
    guest: Option<visits::Guest>,
    /// Only set while the click on "Take over" is handled.
    take_over: bool,
    /// The present connection came from that click.
    took_over: bool,
    refusal: Option<visits::Refused>,
    /// Shown in the session window as soon as the desktop is there.
    arrival: Option<String>,

    // Notifications log
    pub notices: Vec<AppNotice>,

    // Reconnect timer tracking
    last_disconnect_at: Option<Instant>,
    retry_clock: visits::RetryClock,
    manual_disconnect: bool,

    // Last applied native states to avoid redundant FFI calls
    cursor_visibility: CursorVisibilityTracker,
    last_key_capture: (bool, bool),

    _frame_task: Task<()>,
    _bridge_task: Task<()>,
    _host_task: Task<()>,
    gamepad_task: Option<Task<()>>,
    /// The Host of this session takes a gamepad from this device.
    pub(super) host_gamepad: bool,
    _tick_task: Task<()>,
    _route_task: Task<()>,
    _pacer_due_task: Task<()>,
    /// Wakes the due-wake task when a frame is enqueued, so its sleep
    /// is reset to the new earliest release instead of overshooting.
    pacer_due_tx: Sender<()>,
}

#[derive(Default)]
struct DesktopClipboard {
    #[cfg(target_os = "linux")]
    text_permissions: Option<tokio::sync::watch::Sender<deskpane_host::linux::clipboard::TextPermission>>,
    #[cfg(windows)]
    grants: crate::transport::client::ClipboardGrants,
}

impl LocalClipboard for DesktopClipboard {
    fn pending(&mut self) -> Option<i64> {
        NativeBridge::clipboard_pending()
    }
    fn change_count(&mut self) -> i64 {
        NativeBridge::clipboard_change_count()
    }
    fn read_text(&mut self) -> ClipboardText {
        NativeBridge::clipboard_read_text(
            #[cfg(windows)]
            &|| self.grants.live(),
        )
    }
    fn set_access(&mut self, access: ClipboardAccess) {
        #[cfg(windows)]
        if access == ClipboardAccess::Off {
            self.grants = Default::default();
        }
        #[cfg(not(target_os = "linux"))]
        NativeBridge::clipboard_set_access(access);
        #[cfg(target_os = "linux")]
        NativeBridge::clipboard_set_client_access(
            access,
            self.text_permissions.as_ref().map(|tx| tx.subscribe()),
        );
        #[cfg(target_os = "linux")]
        if access == ClipboardAccess::Off {
            self.text_permissions = None;
        }
    }
    #[cfg(target_os = "linux")]
    fn set_linux_text_permission(&mut self, permission: tokio::sync::watch::Receiver<()>) {
        if let Some(tx) = &self.text_permissions {
            tx.send_replace(permission);
        } else {
            self.text_permissions = Some(tokio::sync::watch::channel(permission).0);
        }
    }
    #[cfg(windows)]
    fn set_windows_grants(&mut self, grants: crate::transport::client::ClipboardGrants) {
        let (files, images) = self.grants.changed(&grants);
        if files || images {
            NativeBridge::clipboard_reset_formats(files, images);
        }
        self.grants = grants;
    }
    #[cfg(windows)]
    fn check_windows_write(&mut self, _held: &Held) {
        if self.grants.live() {
            NativeBridge::clipboard_change_count_with_grants(&self.grants);
        }
    }
    #[cfg(windows)]
    fn download_count(&mut self) -> Option<i64> {
        if !self.grants.live() {
            return None;
        }
        NativeBridge::clipboard_download_count()
    }
    #[cfg(windows)]
    fn accepts_file_grant(&self, grant: &crate::model::file_clipboard::FileGrant) -> bool {
        self.grants.accepts_files(grant)
    }
    #[cfg(windows)]
    fn accepts_image_grant(&self, grant: &crate::transport::ImageGrant) -> bool {
        self.grants.accepts_image(grant)
    }
    #[cfg(windows)]
    fn accepts_text_grant(&self, grant: &crate::transport::TextGrant) -> bool {
        self.grants.accepts_text(grant)
    }
    fn write_text(&mut self, text: &str) -> Option<i64> {
        NativeBridge::clipboard_write_string(
            text,
            #[cfg(windows)]
            &|| self.grants.live(),
        ).then(NativeBridge::clipboard_change_count)
    }
    fn read_files(&mut self) -> Option<Vec<std::path::PathBuf>> {
        NativeBridge::clipboard_read_file_paths(
            #[cfg(windows)]
            &|| self.grants.files().is_some(),
        )
    }
    #[cfg(windows)]
    fn write_fetched_files(
        &mut self,
        paths: &[std::path::PathBuf],
        expected: i64,
        grant: &crate::model::file_clipboard::FileGrant,
        current: &dyn Fn() -> bool,
    ) -> Option<i64> {
        NativeBridge::clipboard_write_file_paths_if_unchanged(paths, expected, &|| {
            current() && self.grants.accepts_files(grant)
        })
    }
    #[cfg(not(windows))]
    fn write_files(&mut self, paths: &[std::path::PathBuf], expected: i64) -> Option<i64> {
        #[cfg(target_os = "macos")]
        return NativeBridge::clipboard_write_file_paths_if_unchanged(paths, expected);
        // The other bridges do not have it yet. A copy made during the write
        // is lost there, and one made right after it is taken for this one.
        #[cfg(not(any(windows, target_os = "macos")))]
        (self.change_count() == expected && NativeBridge::clipboard_write_file_paths(paths))
            .then(NativeBridge::clipboard_change_count)
    }
    fn counts_while_off(&self) -> bool {
        // Keep Windows conservative across unobserved changes while access was
        // off. The other bridges have no count at all then.
        cfg!(target_os = "macos")
    }
    fn read_image(&mut self) -> Result<Option<PendingImage>, Unreadable> {
        #[cfg(windows)]
        if self.grants.images().is_none() {
            return Err(Unreadable);
        }
        NativeBridge::clipboard_read_image(
            #[cfg(windows)]
            &|| self.grants.images().is_some(),
        )
    }
    fn write_image(&mut self, image: PreparedImage, expected: i64) -> Option<i64> {
        NativeBridge::clipboard_write_image(
            image,
            expected,
            #[cfg(windows)]
            &|| self.grants.images().is_some(),
        )
    }
}

impl TextEvents for AppController {
    type Hold = Held;
    fn access(&mut self) -> Access<'_> { self.clipboard_access() }

    fn control_sender(&self) -> (&HostSessionClient, &InputSessionController) {
        (&self.host_client, &self.input_controller)
    }

    fn control_inputs(&mut self) -> Option<(&mut InputSessionController, &mut bool)> {
        self.preview.clear();
        (self.desktop_access.input && self.host_link().is_connected())
            .then_some((&mut self.input_controller, &mut self.host_control_enabled))
    }

    fn refresh(&mut self) { self.sync_clipboard_access(); }

    fn hold_for_text(&mut self, update: &ClipboardUpdate) -> Option<Held> {
        let held = self.hold_clipboard()?;
        // An image of ours replaces what the Host sent before it knew of it,
        // but only once it is offered. Until then the Host's copy wins.
        let news = self.clipboard_controller.is_news(update);
        self.with_images(|images, session| images.give_way(session, news)).then_some(held)
    }

    fn text_written(&mut self) {
        self.images.host_text_written();
        self.note_synced();
    }

    fn text_answered(&mut self) {
        self.settle_paste();
        if self.clipboard_state.is_on() {
            self.note_synced();
        }
    }
}

pub(crate) fn accepts_decode(last: Option<u16>, seq: u16) -> bool {
    last.is_none_or(|prev| (1..0x8000).contains(&seq.wrapping_sub(prev)))
}

/// Whether a controller update should schedule a render. A
/// synchronized pacing queue that just restarted from empty always
/// notifies, even while the previous picture is still within the
/// 100 ms suppression interval.
pub(super) fn should_notify_ui(now: bool, pacer_restarted: bool, wait: bool) -> bool {
    now || pacer_restarted || !wait
}

impl AppController {
    pub fn new(
        initial_source_override: Option<String>,
        auto_exit_secs: Option<u64>,
        cx: &mut Context<Self>,
    ) -> Self {
        let (bridge, shared_video, frame_wakeup_rx, bridge_event_rx) = NativeBridge::new();
        let bridge = Arc::new(bridge);
        let pairing_store = PairingStore::open_default();
        let key = pairing_store.path().with_file_name("client_iroh.key");
        let directory = Arc::new(crate::transport::directory::Directory::open_default());
        let learned = directory.learned();
        let device = crate::transport::IrohTransport::new(key).with_directory(directory.clone());
        let pending = pairing_store.path().with_file_name("client_pending.json");
        let codes = crate::transport::code::Codes::new(
            device.clone(),
            directory,
            Arc::new(crate::model::pending::PendingStore::new(pending)),
        );
        let prefs_store = Arc::new(ClientPrefsStore::open_default());
        let (pairings, written) =
            Pairings::open(pairing_store, codes.pending.clone(), prefs_store.clone());
        let transport = Self::watch_pairing_refusals(crate::transport::DeskPaneTransport(device), cx);
        let (host_client, host_event_rx) = HostSessionClient::new(transport);
        host_client.set_media_bridge(bridge.clone());
        host_client.set_local_clipboard(NativeBridge::clipboard_supported());
        host_client.set_local_images(NativeBridge::clipboard_image_supported());
        let host_client = Arc::new(host_client);

        let store_data = pairings.shown();
        let mcp = crate::mcp::McpService::open_default(&store_data, host_client.transport());
        let initial_host = store_data.hosts.first();
        let selected_host_id = initial_host.map(|h| h.host_id.clone());
        let selected_display_id = initial_host.and_then(|h| h.selected_display_id.clone());
        let initial_clipboard_state = if initial_host.is_some_and(|h| h.clipboard_enabled) {
            ClipboardSyncState::On {
                last_synced_at: None,
            }
        } else {
            ClipboardSyncState::Off
        };

        let history_store = SessionHistoryStore::open_default();
        let session_history = history_store.load();
        let mut saved_prefs = prefs_store.load();
        if saved_prefs.initialize_profiles(&store_data.hosts, (&bridge.audio_snapshot()).into())
            && let Err(err) = prefs_store.save(&saved_prefs) {
            tracing::warn!(?err, "failed to migrate device preferences");
        }

        let video_devices = bridge.list_video_devices();
        let clipboard_controller =
            ClipboardSyncController::new(store_data.client_id.clone(), 0);

        let saved_sync_policy = saved_prefs.profile(selected_host_id.as_deref()).sync_mode;
        let av_sync = Arc::new(parking_lot::Mutex::new(AvSyncEngine::new(saved_sync_policy)));
        let mode_classifier = ModeClassifier::new(saved_sync_policy);
        let sync_snapshot = av_sync.lock().snapshot(Instant::now(), 0);
        let video_router = VideoSourceRouter::new(VideoSourcePreference::Auto, initial_source_override, false, &[]);
        let audio_snapshot = bridge.audio_snapshot();

        let frame_task = Self::spawn_frame_pump(frame_wakeup_rx, cx);
        let bridge_task = Self::spawn_bridge_events(bridge_event_rx, cx);
        let host_task = Self::spawn_host_events(host_event_rx, cx);
        let tick_task = Self::spawn_periodic_tick(auto_exit_secs, cx);
        let (pacer_due_tx, pacer_due_rx) = async_channel::bounded(1);
        let pacer_due_task = Self::spawn_pacer_due_wake(pacer_due_rx, cx);
        let route_task = Self::spawn_learned_routes(learned, cx);
        let pairing_task = Self::spawn_written_changes(written.clone(), cx);

        let remote_app_manager = Arc::new(crate::remote_app::RemoteAppManager::new(bridge.clone()));
        let mut controller = Self {
            bridge,
            shared_video,
            host_client,
            mcp,
            mcp_desktop_pairing: None,
            mcp_ui_digest: (0, 0, 0, 0, 0),
            pairings,
            _pairing_task: pairing_task,
            #[cfg(all(test, target_os = "macos"))]
            written,
            quitting: None,
            history_store,
            main_notice: prefs_store.take_recovery_notice().then(tr::preferences_recovered),
            prefs_store,
            updates: cx.new(|cx| super::updates::Updater::new(!saved_prefs.skip_update_check, cx)),
            prefs: saved_prefs,
            media_host_id: None,
            host_video_policy: false,
            host_limits: HostLimits::default(),
            display_hz: DEFAULT_HZ,
            display_hz_known: false,
            pacer_restarted: false,
            host_scene: false,
            app_scene: None,
            host_virtual_display: false,
            host_office_chroma_444: false,
            host_local_synced_cursor: false,
            stream_cursor_mode: None,
            remote_cursor_owner: None,
            virtual_display: None,
            followed_virtual_id: None,
            pending_follow_virtual_id: None,
            vd_auto_apply: Default::default(),
            vd_log: Default::default(),
            local_pcm: false,
            remote_pcm: false,
            audio_stream_id: BROADCAST_STREAM_ID,
            requested_audio: None,
            actual_audio: None,
            store_data,
            selected_host_id,
            session_history,
            video_router,
            video_devices,
            video_signal: VideoSignal::NoDevice,
            current_frame: None,
            preview: preview::Preview::default(),
            previews: Default::default(),
            picture_cleanup: crate::model::last_picture::Cleanup::start(crate::platform::profile_dir()),
            received_frames: 0,
            presented_frames: 0,
            dropped_frames: 0,
            capture_fps: 0.0,
            render_fps: 0.0,
            render_fps_start: Instant::now(),
            render_fps_frames: 0,
            host_supports_video_stream: false,
            host_supports_audio_stream: false,
            power_capable_by_host: Default::default(),
            pending_power_off: Default::default(),
            network_video_codec: None,
            network_video_encoder: None,
            network_video_chroma: None,
            network_video_chroma_reason: None,
            chroma_runtime_fallback: false,
            network_video_encoder_diagnostics: None,
            network_video_bitrate_mbps: 0.0,
            network_video_status_note: None,
            stream: Default::default(),
            av_sync,
            mode_classifier,
            sync_snapshot,
            video_pacer: VideoPacingQueue::default(),
            last_applied_audio_extra_ms: 0.0,
            network_audio_status_note: None,
            input_since: Instant::now(),
            audio_snapshot,
            lifecycle: SessionLifecycle::new(),
            host_control_enabled: false,
            host_control_paused: false,
            desktop_access: DesktopAccess::default(),
            remote_displays: Vec::new(),
            cached_displays_by_host: HashMap::new(),
            selected_display_id,
            last_connect_error: None,
            input_controller: InputSessionController::native(),
            file_clipboard_controller: crate::model::file_clipboard::FileClipboardController::new(
                clipboard_controller.local_device_id.clone(),
                NativeBridge::clipboard_change_count(),
            ),
            clipboard_controller,
            clipboard_state: initial_clipboard_state,
            access: AccessState::default(),
            clipboard_owner: ClipboardOwner::open_default(),
            images: SessionImages::default(),
            local_clipboard: Box::new(DesktopClipboard::default()),
            cursor_state: CursorPresentationState::default(),
            main_window: None,
            session_window: None,
            awaiting_desktop: false,
            terminal_windows: HashMap::new(),
            file_transfer_windows: HashMap::new(),
            remote_app_manager,
            remote_app_windows: HashMap::new(),
            remote_app_window_hosts: HashMap::new(),
            file_transfer_views: HashMap::new(),
            video_pressure: deskpane_host::file_transfer::VideoQueuePressure::new(),
            desktop_used: Instant::now(),
            session_started_at: None,
            session_mode_was_control: false,
            resume_on_canvas_click: false,
            fullscreen_chrome: FullscreenChromeState::default(),
            hud_visible: false,
            status_open: false,
            scale_mode: ScaleMode::FitWindow,
            brightness: 1.0,
            forward_system_shortcuts: true,
            relative_mouse_mode: false,
            host_update: Default::default(),
            auto_reconnect: false,
            release_hint_until: None,
            session_toast: None,
            pairing_in_progress: false,
            pairing_status: None,
            pair_generation: 0,
            pending_pair_target: None,
            codes,
            code_failure: None,
            retried: None,
            unfinished: Default::default(),
            visits: Vec::new(),
            guest: None,
            take_over: false,
            took_over: false,
            refusal: None,
            arrival: None,
            notices: Vec::new(),
            last_disconnect_at: None,
            retry_clock: Default::default(),
            manual_disconnect: false,
            cursor_visibility: CursorVisibilityTracker::default(),
            last_key_capture: (false, true),
            _frame_task: frame_task,
            _bridge_task: bridge_task,
            _host_task: host_task,
            gamepad_task: None,
            host_gamepad: false,
            _tick_task: tick_task,
            _route_task: route_task,
            _pacer_due_task: pacer_due_task,
            pacer_due_tx,
        };
        controller.reconcile_standby_preview_for_selected_host();
        controller
    }

    fn spawn_frame_pump(rx: Receiver<()>, cx: &mut Context<Self>) -> Task<()> {
        cx.spawn(async move |this, cx| {
            while rx.recv().await.is_ok() {
                let Ok(wake) = this.update(cx, |ctrl, cx| {
                    let last = ctrl.stream.last_decode;
                    let shown = ctrl.presented_frames;
                    ctrl.consume_latest_frame();
                    ctrl.sync_cursor_visibility();
                    ctrl.notify_ui(ctrl.presented_frames != shown, cx);
                    ctrl.video_wake(ctrl.stream.last_decode != last, cx)
                }) else {
                    break;
                };
                // The frame source enters GPUI. Release the entity and app
                // borrows above first, and keep normal refresh as fallback.
                if let Some(wake) = wake {
                    wake();
                }
            }
        })
    }

    /// Releases held frames at their hold expiry with VSync off, even
    /// when no new frame arrives and no refresh tick intervenes. The
    /// sleep is raced against an enqueue signal, so the first frame
    /// into an empty queue resets it to that frame's release instead of
    /// waiting out a stale idle sleep. Signals come only from switching
    /// to unsynced playback or an earliest-deadline change, so
    /// a no-progress attempt cannot rearm itself: it backs off and
    /// yields. At a deadline the window is notified first, then a draw
    /// is requested, so a deferred early draw still renders on the
    /// next refresh. A generation (epoch) change cancels a pending
    /// attempt.
    fn spawn_pacer_due_wake(
        rx: Receiver<()>,
        cx: &mut Context<Self>,
    ) -> Task<()> {
        cx.spawn(async move |this, cx| {
            let mut retry = crate::sync::engine::DueWakeRetry::default();
            loop {
                let state = match this.update(cx, |ctrl, cx| {
                    let now = cx.background_executor().now();
                    let wait = crate::sync::engine::due_wake_wait(
                        !ctrl.vsync_enabled(),
                        ctrl.video_pacer.is_empty(),
                        ctrl.video_pacer.next_release_at(),
                        now,
                    )
                    .max(retry.floor(now));
                    (wait, ctrl.stream.epoch())
                }) {
                    Ok(state) => state,
                    Err(_) => break,
                };
                if !retry.arm(state.1) {
                    // Generation changed: cancel the pending attempt.
                    continue;
                }
                tokio::select! {
                    _ = cx.background_executor().timer(state.0) => {}
                    received = rx.recv() => {
                        if received.is_err() {
                            break;
                        }
                    }
                }
                let attempted = this.update(cx, |ctrl, cx| {
                    // Check for progress only after the sleep, when a
                    // refresh triggered by the last attempt has had a
                    // chance to consume the front frame. Checking
                    // immediately after the attempt would always look
                    // like no progress and accumulate backoff across
                    // frames that were in fact delivered.
                    let now = cx.background_executor().now();
                    if !retry.arm(ctrl.stream.epoch()) {
                        return None;
                    }
                    let backoff = retry.observe(
                        now,
                        ctrl.video_pacer.next_release_at(),
                        ctrl.video_pacer.is_empty(),
                    );
                    if ctrl.vsync_enabled() || !backoff.is_zero() || !ctrl.video_pacer.has_due(now) {
                        return None;
                    }
                    // Notify first, so a render is scheduled even if
                    // the early draw below cannot run.
                    ctrl.notify_ui(true, cx);
                    let front = ctrl.video_pacer.next_release_at();
                    Some((ctrl.video_wake(true, cx), front))
                });
                let Ok(Some((wake, front))) = attempted else { continue };
                retry.record_attempt(front);
                if let Some(wake) = wake {
                    wake();
                }
            }
        })
    }

    /// An early draw for a picture that this update picked, if one is allowed.
    /// Available in every video mode; power and thermal limits still defer
    /// to the next refresh. With VSync off, a held frame whose audio-sync
    /// hold has expired also wakes the window, so it need not wait for a
    /// tick or for the next decoded frame.
    fn video_wake(&mut self, changed: bool, cx: &App) -> Option<impl FnOnce() + use<>> {
        let eligible = self.can_draw_video();
        let changed = changed
            || (!self.vsync_enabled() && self.video_pacer.has_due(Instant::now()));
        let wake = self.stream.video_draw.after_update(cx, eligible, changed)?;
        // Keep the session window's link and pacer in step with the saved
        // choice at wake time, even if no draw has run since it changed.
        self.sync_video_presentation();
        // A fast synchronized stream normally needs just one draw per
        // tick. If the link skips a refresh, allow the bounded extra
        // video draw while keeping Metal synchronized.
        #[cfg(target_os = "macos")]
        let pair = crate::sync::video_draw::video_wake_is_pair(
            self.requested_fps(),
            self.display_hz,
            self.vsync_enabled(),
        ) || wake.missed_video_refresh();
        Some(move || {
            #[cfg(target_os = "macos")]
            if pair {
                return wake.request_video();
            }
            wake.request();
        })
    }

    /// Signals the due-wake task only when the earliest deadline
    /// actually moved, so its sleep is reset to the new front instead
    /// of overshooting it. Unsynced pacing only: the due-wake task
    /// releases frames itself, synced draws wait for refreshes.
    fn signal_pacer_deadline_change(&self, earliest_before: Option<Instant>) {
        if !self.vsync_enabled() && self.video_pacer.next_release_at() != earliest_before {
            let _ = self.pacer_due_tx.try_send(());
        }
    }

    /// Applies the saved VSync choice to the session window's display
    /// link and to the pacing queue, without waiting for the next draw.
    fn sync_video_presentation(&mut self) {
        let unsynced = !self.vsync_enabled();
        self.stream.video_draw.set_unsynced_video(unsynced);
        // A switch can leave the front unchanged while the task is
        // asleep. Repeated draws and video wakes must not rearm it.
        if self.video_pacer.set_unsynced(unsynced) {
            let _ = self.pacer_due_tx.try_send(());
        }
    }

    /// Pass `now` when the update changed a picture. Anything else can wait for
    /// the next picture while a game streams, so that it does not use up a
    /// display refresh to draw the same picture again.
    fn notify_ui(&mut self, now: bool, cx: &mut Context<Self>) {
        // Only measured on macOS.
        let wait = cfg!(target_os = "macos")
            && self.can_draw_video()
            && self.stream.next_picture_is_near(Instant::now());
        if should_notify_ui(now, std::mem::take(&mut self.pacer_restarted), wait) {
            cx.notify();
        }
    }

    fn spawn_bridge_events(rx: Receiver<BridgeEvent>, cx: &mut Context<Self>) -> Task<()> {
        cx.spawn(async move |this, cx| {
            while let Ok(ev) = rx.recv().await {
                let alive = this
                    .update(cx, |ctrl, cx| {
                        ctrl.handle_bridge_event(ev, cx);
                        ctrl.notify_ui(false, cx);
                    })
                    .is_ok();
                if !alive {
                    break;
                }
            }
        })
    }

    fn spawn_host_events(rx: Receiver<HostClientEvent>, cx: &mut Context<Self>) -> Task<()> {
        cx.spawn(async move |this, cx| {
            while let Ok(ev) = rx.recv().await {
                let Ok(wake) = this.update(cx, |ctrl, cx| {
                    let last = ctrl.stream.last_decode;
                    let shown = ctrl.presented_frames;
                    ctrl.handle_host_event(ev, cx);
                    let pruned = ctrl.prune_preview(cx);
                    ctrl.notify_ui(pruned || ctrl.presented_frames != shown, cx);
                    // Health can release a decoded picture that waited for its
                    // epoch, before the frame pump gets to it.
                    ctrl.video_wake(ctrl.stream.last_decode != last, cx)
                }) else {
                    break;
                };
                if let Some(wake) = wake {
                    wake();
                }
            }
        })
    }

    fn spawn_periodic_tick(auto_exit_secs: Option<u64>, cx: &mut Context<Self>) -> Task<()> {
        let start = Instant::now();
        cx.spawn(async move |this, cx| {
            let mut ticks: u64 = 0;
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(200))
                    .await;
                ticks = ticks.wrapping_add(1);
                let should_exit = crate::update::remote::replaced()
                    || auto_exit_secs.is_some_and(|secs| start.elapsed() >= Duration::from_secs(secs));
                let alive = this
                    .update(cx, |ctrl, cx| {
                        let shown = ctrl.presented_frames;
                        ctrl.on_periodic_tick(ticks);
                        ctrl.expire_unfinished(cx);
                        let pruned = ctrl.prune_preview(cx);
                        let mcp_changed = ctrl.sync_mcp_runtime();
                        if ticks.is_multiple_of(15) && ctrl.is_session_open() {
                            ctrl.fetch_previews(cx);
                        }
                        if ticks.is_multiple_of(50) {
                            ctrl.picture_cleanup.retry();
                            if ctrl.prefs_store.preview_save_pending()
                                && ctrl.prepare_preferences().is_ok()
                                && ctrl.prefs_store.retry_preview_save(&mut ctrl.prefs).is_ok()
                            {
                                cx.notify();
                            }
                        }
                        if should_exit {
                            ctrl.quit(cx);
                        }
                        ctrl.notify_ui(
                            pruned || mcp_changed || ctrl.presented_frames != shown,
                            cx,
                        );
                    })
                    .is_ok();
                if !alive || should_exit {
                    break;
                }
            }
        })
    }

    /// GPUI notifies observers after removing the window, just before
    /// checking whether to quit. Take over only while a desktop is draining
    /// or a pairing is being saved.
    pub fn watch_last_window(
        cx: &App, client: Arc<HostSessionClient>, saved: impl Fn() -> bool + 'static,
        quit_on_close: impl Fn() -> bool + 'static, quit: impl Fn(&mut App) + Clone + 'static,
    ) {
        cx.on_window_closed(move |cx, _| {
            if cx.windows().is_empty() && quit_on_close()
                && (client.has_pending_shutdown() || !saved())
            {
                cx.set_quit_mode(QuitMode::Explicit);
                cx.defer(quit.clone());
            }
        }).detach();
    }

    pub fn shutdown(&mut self) -> impl Future<Output = ()> + use<> {
        self.preview.clear();
        self.picture_cleanup.retry();
        self.record_active_session_history();
        // The key ends with the app, so nobody could return.
        if self.session_host_id().is_some_and(crate::model::store::is_visit) {
            self.host_client.end_visit_on_disconnect();
        }
        self.finish_desktop_session("app_quit");
        self.session_window = None;
        self.session_started_at = None;
        self.bridge.set_cursor_hidden(false, self.cursor_visibility.generation());
        self.cursor_visibility.note_unhidden();
        self.bridge.set_key_capture(false, false);
        self.bridge.stop_video();
        self.mcp.shutdown();
        self.host_client.wait_for_shutdown()
    }

    fn sync_mcp_runtime(&mut self) -> bool {
        self.mcp.retry_policy_handoff();
        // Only report a desktop session while a desktop session is actually
        // open; standby preview also populates `media_host_id`.
        let desktop = mcp_desktop_session_snapshot(
            self.is_session_open(),
            self.session_host_id(),
            self.mcp_desktop_pairing,
            self.effective_control_state(),
        );
        self.mcp.set_desktop_session(desktop);
        let activity = self.mcp.activity.snapshot();
        let latest_audit = self
            .mcp
            .audit
            .recent(1)
            .first()
            .map_or(0, |record| record.event_id);
        let sessions_hash = {
            use std::hash::{Hash, Hasher};
            let mut hasher = std::collections::hash_map::DefaultHasher::new();
            for s in self.mcp.sessions.list_all_terminal_sessions_for_ui() {
                s.session_id.hash(&mut hasher);
                s.status.hash(&mut hasher);
                s.cols.hash(&mut hasher);
                s.rows.hash(&mut hasher);
            }
            hasher.finish()
        };
        let digest = (
            self.mcp.policy.revision(),
            activity.connected_agents.len(),
            activity.active_operations.len(),
            latest_audit,
            sessions_hash,
        );
        if digest != self.mcp_ui_digest {
            self.mcp_ui_digest = digest;
            true
        } else {
            false
        }
    }

    pub fn set_mcp_enabled(&mut self, enabled: bool, cx: &mut Context<Self>) -> Result<(), String> {
        let res = self.mcp.set_enabled(enabled).map_err(|err| err.to_string());
        if res.is_err() {
            self.push_notice(NoticeLevel::Error, tr::mcp_action_failed().to_string());
        }
        cx.notify();
        res
    }

    pub fn mcp_stop_all(&mut self, cx: &mut Context<Self>) {
        if let Err(err) = self.mcp.emergency_stop_all() {
            tracing::warn!(%err, "failed to persist MCP emergency stop");
            self.push_notice(NoticeLevel::Error, tr::mcp_action_failed().to_string());
        }
        cx.notify();
    }

    pub fn mcp_register_agent(&mut self, agent_id: &str, cx: &mut Context<Self>) -> bool {
        let ok = self.mcp.register_agent(agent_id, agent_id).is_ok();
        if !ok {
            self.push_notice(NoticeLevel::Warning, tr::mcp_action_failed().to_string());
        }
        cx.notify();
        ok
    }

    pub fn mcp_revoke_agent(&mut self, agent_id: &str, cx: &mut Context<Self>) {
        if let Err(err) = self.mcp.revoke_agent(agent_id) {
            tracing::warn!(%err, "failed to revoke MCP agent");
            self.push_notice(NoticeLevel::Error, tr::mcp_action_failed().to_string());
        }
        cx.notify();
    }

    pub fn mcp_toggle_grant(
        &mut self,
        agent_id: &str,
        host_id: &str,
        action: crate::mcp::policy::McpAction,
        scope: crate::mcp::policy::GrantScope,
        cx: &mut Context<Self>,
    ) {
        let snapshot = self.mcp.policy.snapshot();
        let existing = snapshot.grants.into_iter().find(|g| {
            g.agent_id == agent_id && g.host_id == host_id && g.action == action && g.scope == scope
        });
        let result = match existing {
            Some(grant) => self.mcp.revoke_grant(&grant.grant_id).map(|_| ()),
            None => self.mcp.grant(agent_id, host_id, action, scope).map(|_| ()),
        };
        if let Err(err) = result {
            tracing::warn!(%err, "failed to update MCP grant");
            self.push_notice(NoticeLevel::Error, tr::mcp_action_failed().to_string());
        }
        cx.notify();
    }

    pub fn mcp_revoke_grant(&mut self, grant_id: &str, cx: &mut Context<Self>) {
        if let Err(err) = self.mcp.revoke_grant(grant_id) {
            tracing::warn!(%err, "failed to revoke MCP grant");
            self.push_notice(NoticeLevel::Error, tr::mcp_action_failed().to_string());
        }
        cx.notify();
    }

    // MARK: - Queries

    pub fn host_link(&self) -> &HostLink {
        &self.lifecycle.host_link
    }

    pub fn desired_control_state(&self) -> ControlState {
        self.lifecycle.desired_control_state
    }

    pub fn is_session_open(&self) -> bool {
        self.lifecycle.session_open || self.session_window.is_some()
    }

    pub fn selected_host(&self) -> Option<&PairedHostRecord> {
        self.host(self.selected_host_id.as_deref()?)
    }

    pub fn active_video_device_id(&self) -> Option<&str> {
        self.video_router.active_video_device_id.as_deref()
    }

    pub fn network_video_active(&self) -> bool {
        self.video_router.network_video_active
    }

    pub fn network_audio_active(&self) -> bool {
        self.video_router.network_audio_active
    }

    pub fn network_video_availability(&self) -> NetworkVideoAvailability {
        let selected_host = self.session_host();
        let selected_link = self.lifecycle.host_link_for(selected_host.map(|h| h.host_id.as_str()));
        if selected_link.is_connected() && !self.desktop_access.available {
            return NetworkVideoAvailability::Unavailable {
                reason: if matches!(selected_link, HostLink::Connected { transport: TransportKind::Iroh, .. }) {
                    tr::no_shared_desktop_reconnect()
                } else {
                    tr::no_shared_desktop_pair()
                }.into(),
            };
        }
        resolve_network_video_availability(
            selected_host.map(|h| h.host_name.as_str()),
            selected_host.map(transport_kind_for_host),
            &selected_link,
            self.host_supports_video_stream,
        )
    }

    pub fn is_network_video_selected(&self) -> bool {
        let avail = self.network_video_availability();
        self.video_router.is_network_selected(&avail)
    }

    pub fn is_network_video_armed_standby(&self) -> bool {
        let avail = self.network_video_availability();
        self.video_router.is_armed_network_standby(&avail)
    }

    pub fn main_audio_summary(&self) -> String {
        if self.audio_snapshot.is_network_audio() {
            return self.audio_snapshot.summary();
        }
        if self.is_network_video_selected() {
            if self.current_host_link_for_selected().is_connecting() || self.network_video_active()
            {
                return tr::net_audio_starting_main().to_string();
            }
            return tr::net_audio_on_open().to_string();
        }
        self.audio_snapshot.summary()
    }

    pub fn main_audio_detail(&self) -> String {
        if self.audio_snapshot.is_network_audio() {
            return self.audio_snapshot.detail();
        }
        if self.is_network_video_selected() {
            if self.current_host_link_for_selected().is_connecting() || self.network_video_active()
            {
                return tr::audio_starting_main().to_string();
            }
            return tr::audio_on_open().to_string();
        }
        self.audio_snapshot.summary()
    }

    pub fn session_audio_summary(&self) -> String {
        if self.audio_snapshot.is_network_audio() {
            return self.audio_snapshot.summary();
        }
        if self.is_network_video_selected() {
            if self.lifecycle.host_link.is_connecting() || self.network_video_active() {
                return tr::net_audio_starting().to_string();
            }
            return tr::net_audio_on_connect().to_string();
        }
        self.audio_snapshot.summary()
    }

    pub fn session_audio_detail(&self) -> String {
        if self.audio_snapshot.is_network_audio() {
            return self.audio_snapshot.detail();
        }
        if self.is_network_video_selected() {
            if self.lifecycle.host_link.is_connecting() || self.network_video_active() {
                return tr::audio_starting().to_string();
            }
            return tr::audio_on_connect().to_string();
        }
        self.audio_snapshot.summary()
    }

    fn armed_network_video_signal() -> VideoSignal {
        VideoSignal::NoSignal {
            device_name: Some(tr::network_video().to_string()),
            reason: Some(tr::network_video_armed().to_string()),
        }
    }

    pub fn language(&self) -> &str {
        &self.prefs.language
    }

    pub fn set_language(&mut self, tag: &str, cx: &mut Context<Self>) -> std::io::Result<()> {
        self.prepare_preferences()?;
        self.prefs_store.save_language(&mut self.prefs, tag)?;
        tr::apply(tag);
        sync_component_locale();
        cx.emit(LanguageChanged);
        cx.refresh_windows();
        cx.notify();
        Ok(())
    }

    pub(super) fn set_automatic_updates(&mut self, on: bool, cx: &mut Context<Self>) -> std::io::Result<()> {
        self.prepare_preferences()?;
        self.prefs_store.update(&mut self.prefs, |prefs| prefs.skip_update_check = !on)?;
        self.updates.update(cx, |updates, cx| updates.set_automatic(on, cx));
        Ok(())
    }

    /// This process was started by an update.
    pub fn updated(&mut self, cx: &mut Context<Self>) {
        self.updates.update(cx, |updates, _| updates.arrived());
        self.push_notice(NoticeLevel::Success, tr::updated_to(deskpane_host::VERSION));
        // The service runs its own copy. The same click covers it, with the
        // usual administrator prompt.
        #[cfg(windows)]
        cx.background_spawn(async {
            let control = crate::platform::local_host::LocalHostControl::default();
            if control.status().upgrade
                && let Err(error) =
                    control.service(crate::platform::local_host::ServiceTask::Upgrade)
            {
                tracing::warn!(%error, "the service was not updated");
            }
        })
        .detach();
    }

    /// Whether quitting would end something that runs or waits for an answer.
    pub(super) fn in_use(&self, cx: &App) -> bool {
        let open = cx.windows();
        self.is_session_open()
            || self.pairing_in_progress
            || self.terminal_windows.values().any(|window| open.contains(window))
    }

    fn show_main_notice(&mut self, message: &'static str) {
        if self.session_window.is_some() {
            self.push_session_toast(NoticeLevel::Warning, message);
        } else {
            self.main_notice = Some(message);
        }
    }

    // Reload before changing a field, including fields nested in a device
    // profile. Startup defaults must not overwrite the recovered preferences.
    fn prepare_preferences(&mut self) -> std::io::Result<()> {
        match self.prefs_store.retry_read(&mut self.prefs) {
            Ok(false) => return Ok(()),
            Ok(true) => {
                self.prefs.initialize_profiles(&self.store_data.hosts, (&self.audio_snapshot).into());
                self.keep_visit_preferences();
                if self.prefs_store.take_recovery_notice() {
                    self.show_main_notice(tr::preferences_recovered());
                } else if self.main_notice == Some(tr::preferences_save_failed()) {
                    self.main_notice = None;
                }
            }
            Err(error) => {
                self.show_main_notice(tr::preferences_save_failed());
                return Err(error);
            }
        }
        Ok(())
    }

    fn save_preferences(&mut self) {
        if let Err(err) = self.prefs_store.save(&self.prefs) {
            tracing::warn!(?err, "failed to persist client preferences");
            self.show_main_notice(tr::preferences_save_failed());
        }
    }

    pub(super) fn session_host_id(&self) -> Option<&str> {
        self.media_host_id.as_deref()
    }

    pub fn office_chroma_444_pref(&self, host_id: &str) -> bool {
        self.prefs
            .host_profiles
            .get(host_id)
            .is_some_and(|p| p.office_chroma_444)
    }

    pub fn set_office_chroma_444(
        &mut self,
        host_id: &str,
        enabled: bool,
        cx: &mut Context<Self>,
    ) {
        if self.prepare_preferences().is_err() { return; }
        if let Some(profile) = self.prefs.host_profiles.get_mut(host_id) {
            profile.office_chroma_444 = enabled;
        } else {
            return;
        }
        if !enabled && self.session_host_id() == Some(host_id) {
            self.chroma_runtime_fallback = false;
        }
        self.save_preferences();
        if self.session_host_id() == Some(host_id) {
            self.send_video_policy();
        }
        cx.notify();
    }

    pub fn chroma_display_state(&self, host_id: &str) -> crate::model::chroma::ChromaDisplayState {
        let connected = self.is_host_connected_for(host_id);
        let active_session_host = connected && self.session_host_id() == Some(host_id);
        crate::model::chroma::ChromaDisplayState {
            requested: self.office_chroma_444_pref(host_id),
            client_supported: NativeBridge::supports_hevc_444_decode(),
            host_supported: connected && self.host_office_chroma_444,
            connected,
            network_video_active: active_session_host && self.network_video_active(),
            is_game_mode: active_session_host
                && self.mode_classifier.effective_mode() == EffectiveSyncMode::Game,
            runtime_decode_fallback: active_session_host && self.chroma_runtime_fallback,
            host_reported_chroma: if active_session_host {
                self.network_video_chroma
            } else {
                None
            },
            host_reported_reason: if active_session_host {
                self.network_video_chroma_reason.clone()
            } else {
                None
            },
            decoded_pixel_format: if active_session_host {
                self.current_frame.as_ref().map(|f| f.pixel_format)
            } else {
                None
            },
        }
    }

    pub fn bitrate_state(&self) -> crate::model::bitrate::BitrateState {
        let host_id = self.session_host_id();
        let (width, height) = self
            .current_frame
            .as_ref()
            .filter(|f| f.width > 0 && f.height > 0)
            .map(|f| (f.width, f.height))
            .or_else(|| {
                let id = self.selected_display_id.as_deref();
                self.remote_displays
                    .iter()
                    .find(|d| id.is_some_and(|want| d.id == want))
                    .or_else(|| self.remote_displays.first())
                    .filter(|d| d.width > 0 && d.height > 0)
                    .map(|d| (d.width, d.height))
            })
            .unwrap_or((1920, 1080));
        let codec = self.network_video_codec.unwrap_or(VideoCodec::Hevc);
        let chroma = self.network_video_chroma.unwrap_or_else(|| {
            if host_id.is_some_and(|id| self.chroma_display_state(id).policy_requests_444()) {
                VideoChroma::Yuv444
            } else {
                VideoChroma::Yuv420
            }
        });
        let ctx = crate::model::bitrate::BitrateContext {
            width,
            height,
            fps: self.requested_fps(),
            codec,
            ten_bit: false,
            chroma,
        };
        let manual = host_id.and_then(|id| self.prefs.video_limits_mbps.get(id).copied());
        let auto_start = host_id.and_then(|id| self.prefs.video_start_mbps.get(id).copied());
        crate::model::bitrate::BitrateState::resolve(ctx, manual, auto_start, self.host_limits)
    }

    pub fn video_policy(&self) -> VideoPolicy {
        let bitrate = self.bitrate_state();
        let mut policy = self.host_limits.policy_with_start(
            self.mode_classifier.effective_mode() == EffectiveSyncMode::Game,
            bitrate.manual_limit_mbps,
            bitrate.wire_start_mbps(),
            self.stream.decoder_limit.current(self.effective_requested_fps()),
        );
        policy.office_chroma_444 = self
            .session_host_id()
            .is_some_and(|id| self.chroma_display_state(id).policy_requests_444());
        policy
    }

    pub fn frame_rate(&self) -> FrameRate {
        self.session_host_id()
            .map(|id| self.prefs.frame_rate(id))
            .unwrap_or_default()
    }

    pub fn display_hz(&self) -> u32 {
        self.display_hz
    }

    pub fn requested_fps(&self) -> u32 {
        self.frame_rate().on(self.display_hz)
    }

    pub fn effective_requested_fps(&self) -> u32 {
        self.host_limits.start_fps(self.requested_fps())
    }

    /// The rate the Host reports for the running stream.
    pub fn effective_fps(&self) -> Option<u32> {
        self.stream.target_fps().filter(|_| self.network_video_active())
    }

    /// The saved VSync choice for the live session, on by default when
    /// there is no saved profile for it yet.
    pub fn vsync_enabled(&self) -> bool {
        self.media_host_id
            .as_deref()
            .and_then(|id| self.prefs.host_profiles.get(id))
            .map(|profile| profile.vsync)
            .unwrap_or(true)
    }

    pub fn set_frame_rate(&mut self, rate: FrameRate, cx: &mut Context<Self>) {
        let Some(id) = self.session_host_id().map(str::to_owned) else { return };
        if self.prepare_preferences().is_err() { return; }
        self.prefs.set_frame_rate(&id, rate);
        self.save_preferences();
        self.stream.decoder_limit.reset(self.effective_requested_fps());
        self.send_video_policy();
        cx.notify();
    }

    /// The session window moved to another display, or its mode changed.
    pub fn set_display_hz(&mut self, hz: u32, known: bool) {
        self.display_hz_known = known;
        let changed = hz != self.display_hz;
        if changed {
            self.display_hz = hz;
            self.video_pacer.set_refresh(Duration::from_secs(1) / hz);
        }
        if std::mem::take(&mut self.stream.waiting_for_display) {
            if self.network_video_active() && !self.stream.visibility.suspended() {
                self.request_network_video();
            }
        } else if changed {
            self.follow_frame_rate();
        }
    }

    fn follow_frame_rate(&mut self) {
        self.stream.decoder_limit.target(self.effective_requested_fps());
        self.send_video_policy();
    }

    fn send_video_policy(&self) {
        if self.host_video_policy && self.network_video_active()
            && !self.stream.waiting_for_display && !self.stream.visibility.suspended()
        {
            self.host_client.send(WireMessage::v1(MessageBody::SetVideoPolicy(self.video_policy())));
        }
    }

    pub fn set_video_limit(&mut self, limit: Option<u16>, cx: &mut Context<Self>) {
        let Some(id) = self.session_host_id().map(str::to_owned) else { return };
        if self.prepare_preferences().is_err() { return; }
        match limit {
            Some(v) => {
                self.prefs
                    .video_limits_mbps
                    .insert(id, v.clamp(VideoPolicy::MIN, self.host_limits.max_mbps));
            }
            None => {
                self.prefs.video_limits_mbps.remove(&id);
                self.prefs.video_start_mbps.remove(&id);
            }
        }
        self.save_preferences();
        self.send_video_policy();
        cx.notify();
    }

    /// Adjusts the Auto-mode starting reference when in Auto mode, or updates
    /// the manual cap if the user explicitly enabled one.
    pub fn set_video_bitrate_slider(&mut self, mbps: u16, cx: &mut Context<Self>) {
        let Some(id) = self.session_host_id().map(str::to_owned) else { return };
        if self.prepare_preferences().is_err() { return; }
        let clamped = mbps.clamp(VideoPolicy::MIN, self.host_limits.max_mbps);
        if let Some(limit) = self.prefs.video_limits_mbps.get_mut(&id) {
            *limit = clamped;
        } else {
            self.prefs.video_start_mbps.insert(id, clamped);
        }
        self.save_preferences();
        self.send_video_policy();
        cx.notify();
    }

    pub fn set_sync_mode_policy(&mut self, policy: SyncModePolicy, cx: &mut Context<Self>) {
        let now = Instant::now();
        let next = self.mode_classifier.set_policy(policy);
        {
            let mut sync = self.av_sync.lock();
            sync.set_policy(policy, now);
            sync.set_effective_mode(next, now);
            self.sync_snapshot = sync.snapshot(now, NativeBridge::mach_now_ns());
        }
        if next != EffectiveSyncMode::Media {
            if let Some((frame, held_ms)) = self.video_pacer.flush_to_latest(now) {
                self.present_incoming_frame(frame, held_ms);
            }
        }
        self.apply_audio_extra_buffer_if_needed();
        self.send_scene_lock();
        self.send_video_policy();
        self.reconcile_cursor_mode();
        self.edit_profile(Surface::Session, |p| p.sync_mode = policy);
        cx.notify();
    }

    pub fn set_relative_mouse_mode(&mut self, enabled: bool, cx: &mut Context<Self>) {
        self.edit_profile(Surface::Session, |p| p.relative_mouse = enabled);
        let now = Instant::now();
        let next = self.mode_classifier.set_relative_mouse_mode(enabled, now);
        self.apply_classified_mode(next, now);
        // Relative input decides the cursor even when classification
        // does not change (Auto with host scenes, or manual Media).
        self.reconcile_cursor_mode();
        cx.notify();
    }

    /// Saves the scene for the application the user was looking at, or forgets it.
    pub fn remember_scene(&self, token: u64, mode: Option<Scene>) {
        if self.network_video_active()
            && token != 0
            && self.app_scene.is_some_and(|app| app.token == token)
        {
            self.host_client
                .send(WireMessage::v1(MessageBody::SetAppScene(AppScene { token, mode })));
        }
    }

    fn send_scene_lock(&self) {
        if self.host_scene && self.network_video_active() {
            let lock = MessageBody::SceneLock(self.mode_classifier.manual());
            self.host_client.send(WireMessage::v1(lock));
        }
    }

    /// Privacy-safe interaction signal hooks (never retain keycodes, text, or pixel contents).
    pub fn note_pointer_move(&mut self, norm_x: f64, norm_y: f64, dragging: bool) {
        if !self.network_video_active() {
            return;
        }
        let now = Instant::now();
        let next = self
            .mode_classifier
            .on_pointer_move(norm_x, norm_y, dragging, now);
        self.apply_classified_mode(next, now);
    }

    pub fn note_pointer_button(&mut self, pressed: bool) {
        if pressed {
            self.clipboard_owner.on_input();
        }
        if !self.network_video_active() {
            return;
        }
        let now = Instant::now();
        let next = self.mode_classifier.on_pointer_button(pressed, now);
        self.apply_classified_mode(next, now);
    }

    pub fn note_scroll(&mut self) {
        if !self.network_video_active() {
            return;
        }
        let now = Instant::now();
        let next = self.mode_classifier.on_scroll(now);
        self.apply_classified_mode(next, now);
    }

    fn note_key_activity(&mut self, pressed: bool, is_repeat: bool) {
        if pressed && !is_repeat {
            self.clipboard_owner.on_input();
        }
        if !self.network_video_active() {
            return;
        }
        let now = Instant::now();
        let next = self
            .mode_classifier
            .on_key_activity(pressed, is_repeat, now);
        self.apply_classified_mode(next, now);
    }

    fn apply_classified_mode(&mut self, next: EffectiveSyncMode, now: Instant) {
        let changed = {
            let mut sync = self.av_sync.lock();
            if sync.effective_mode() != next {
                sync.set_effective_mode(next, now);
                self.sync_snapshot = sync.snapshot(now, NativeBridge::mach_now_ns());
                true
            } else {
                false
            }
        };
        if changed && next != EffectiveSyncMode::Media {
            // Instant low-latency return without reconnect, decoder restart, or forced keyframe.
            if let Some((frame, held_ms)) = self.video_pacer.flush_to_latest(now) {
                self.present_incoming_frame(frame, held_ms);
            }
        }
        if changed {
            self.send_video_policy();
            self.apply_audio_extra_buffer_if_needed();
            // Crossing the Office/Game boundary may flip the cursor mode
            // the running stream was started with.
            self.reconcile_cursor_mode();
        }
    }

    fn apply_audio_extra_buffer_if_needed(&mut self) {
        let target = self.av_sync.lock().applied_audio_extra_ms();
        let should_apply = (target - self.last_applied_audio_extra_ms).abs() >= 0.25
            || (target == 0.0 && self.last_applied_audio_extra_ms > 0.0);
        if should_apply {
            self.bridge.set_network_audio_extra_buffer_ms(target);
            self.last_applied_audio_extra_ms = target;
        }
    }

    pub fn active_video_device(&self) -> Option<&VideoDeviceInfo> {
        let id = self.video_router.active_video_device_id.as_deref()?;
        self.video_devices.iter().find(|d| d.id == id)
    }

    pub fn external_capture_card_count(&self) -> usize {
        self.video_devices.iter().filter(|d| d.is_external).count()
    }

    pub fn effective_control_state(&self) -> ControlState {
        ControlState::effective(
            self.lifecycle.desired_control_state,
            self.input_controller.video_signal_active,
            self.lifecycle.host_link.is_connected(),
            self.host_control_enabled && !self.input_controller.display_paused,
        )
    }

    pub fn is_host_connected_for(&self, host_id: &str) -> bool {
        self.lifecycle.is_host_connected_for(host_id)
    }

    pub fn is_host_connecting_for(&self, host_id: &str) -> bool {
        self.lifecycle.is_host_connecting_for(host_id)
    }

    pub fn is_host_error_for(&self, host_id: &str) -> bool {
        self.lifecycle.is_host_error_for(host_id)
    }

    pub fn current_host_link_for_selected(&self) -> HostLink {
        self.lifecycle.host_link_for(self.selected_host_id.as_deref())
    }

    // Browsing a second device (e.g. to open its terminal) does not retarget
    // the session window or its live display / clipboard controls.
    pub(super) fn session_host(&self) -> Option<&PairedHostRecord> {
        self.host(self.session_host_id()?)
    }

    pub(super) fn displays_for(&self, host: &PairedHostRecord) -> &[DisplayInfo] {
        if self.is_host_connected_for(&host.host_id) {
            &self.remote_displays
        } else {
            self.cached_displays_by_host.get(&host.host_id).map_or(&[], Vec::as_slice)
        }
    }

    pub(super) fn display_id_for<'a>(&'a self, host: &'a PairedHostRecord) -> Option<&'a str> {
        if self.is_host_connected_for(&host.host_id) {
            self.selected_display_id.as_deref()
        } else {
            host.selected_display_id.as_deref()
        }
    }

    pub fn last_error_for_selected_host(&self) -> Option<&str> {
        let selected_id = self.selected_host_id.as_deref()?;
        if self.lifecycle.active_host_id.as_deref() == Some(selected_id) {
            if let HostLink::Error(ref err) = self.lifecycle.host_link {
                return Some(err.as_str());
            }
        }
        if let Some((ref err_host_id, ref err_msg)) = self.last_connect_error {
            if err_host_id == selected_id {
                return Some(err_msg.as_str());
            }
        }
        None
    }

    pub fn clear_last_connect_error(&mut self) {
        self.last_connect_error = None;
    }

    pub(super) fn display_label_for(&self, host: &PairedHostRecord) -> String {
        let displays = self.displays_for(host);
        if displays.is_empty() && self.is_host_connected_for(&host.host_id) {
            return tr::no_shared_display().into();
        }
        let selected = self.display_id_for(host);
        let index = displays.iter().position(|d| Some(d.id.as_str()) == selected).unwrap_or(0);
        if let Some(display) = displays.get(index) {
            return crate::transport::client::format_display_label(index, display);
        }
        selected.map_or_else(|| tr::default_display().to_string(), |id| tr::display_id(id))
    }

    pub fn release_hint_visible(&self) -> bool {
        self.effective_control_state() == ControlState::Controlling
            && self
                .release_hint_until
                .is_some_and(|until| Instant::now() < until)
    }

    pub fn session_elapsed_secs(&self) -> u64 {
        self.session_started_at
            .map(|t| t.elapsed().as_secs())
            .unwrap_or(0)
    }

    // MARK: - Frame Consumption & Periodic Tick

    fn consume_latest_frame(&mut self) {
        let now = Instant::now();
        let network_active = self.network_video_active();
        let suspended = self.stream.visibility.suspended();
        let legacy = self.stream.legacy;
        let expected_epoch = self.stream.epoch();

        let drained: Vec<IncomingFrame> = {
            let primary_slot = self.shared_video.primary_slot();
            let mut slot = primary_slot.lock();
            self.received_frames = slot.received_frames;
            self.dropped_frames = slot.dropped_frames;
            self.capture_fps = slot.capture_fps;

            let mut out = Vec::new();
            while let Some(frame) = slot.pending.front() {
                let network = frame.sequence >> 63 != 0;
                let epoch = (frame.sequence >> 16) as u32;
                if network != network_active || (network && suspended) {
                    slot.pending.pop_front();
                    continue;
                }
                // Control and video arrive on independent streams. Preserve a
                // newer frame until the matching health announcement arrives.
                if network && !legacy && Some(epoch) != expected_epoch {
                    break;
                }
                if let Some(f) = slot.pending.pop_front() {
                    out.push(f);
                }
            }
            out
        };

        if self.video_router.should_ignore_bridge_video_event(None) {
            return;
        }

        if !network_active {
            self.video_pacer.clear();
            if let Some(latest) = drained.into_iter().last() {
                self.present_incoming_frame(latest, 0.0);
            }
            return;
        }

        for _ in 0..drained.len() {
            self.mode_classifier.on_video_frame(now);
        }

        let hold_ms = self.av_sync.lock().applied_video_hold_ms();
        if hold_ms < 1.0 {
            let flushed = self.video_pacer.flush_to_latest(now);
            if let Some(latest) = drained.into_iter().last() {
                self.present_incoming_frame(latest, 0.0);
            } else if let Some((frame, held_ms)) = flushed {
                self.present_incoming_frame(frame, held_ms);
            }
            return;
        }

        self.push_paced_frames(drained, now, hold_ms);
    }

    /// Enqueues drained frames into the pacing queue. A transition
    /// from empty to nonempty under VSync records a restart so the
    /// next `notify_ui` renders on the following refresh even inside
    /// the notification suppression interval.
    fn push_paced_frames(&mut self, drained: Vec<IncomingFrame>, now: Instant, hold_ms: f64) {
        let was_empty = self.video_pacer.is_empty();
        let earliest_before = self.video_pacer.next_release_at();
        for frame in drained {
            let epoch = (frame.sequence >> 16) as u32;
            self.video_pacer.push(frame, epoch, now, hold_ms);
        }
        if was_empty && !self.video_pacer.is_empty() && self.vsync_enabled() {
            self.pacer_restarted = true;
        }
        // Reset the due-wake sleep only when the earliest deadline
        // actually changed, so steady arrivals do not churn it.
        self.signal_pacer_deadline_change(earliest_before);
    }

    fn can_draw_video(&self) -> bool {
        crate::sync::video_draw::video_early_draw_eligible(
            self.network_video_active(),
            self.stream.visibility.suspended(),
            self.stream.epoch().is_some(),
        )
    }

    pub(super) fn draw_paced_frame(&mut self, window: &mut Window) {
        self.stream.video_draw.observe(window, self.can_draw_video());
        // Keep the session window's display link in step with the saved
        // choice, including a change made while the session is running.
        self.sync_video_presentation();
        self.stream.video_draw.set_frame_rate_range_for_hz(
            if self.display_hz_known { self.display_hz } else { 0 },
        );
        let earliest_before = self.video_pacer.next_release_at();
        let popped = if self.vsync_enabled() {
            self.video_pacer.pop_for_display(Instant::now())
        } else {
            // Release at hold expiry instead of quantizing to a refresh;
            // the audio-sync hold itself is unchanged.
            self.video_pacer.pop_due(Instant::now())
        };
        if let Some((frame, held_ms)) = popped {
            self.present_incoming_frame(frame, held_ms);
        }
        // A pop that moves the earliest deadline (and leaves frames
        // behind) must reschedule the due-wake task, or it sleeps out
        // a stale backoff past the next frame's deadline.
        self.signal_pacer_deadline_change(earliest_before);
        if self.video_pacer.needs_animation_frame() {
            window.request_animation_frame();
        }
    }

    fn present_incoming_frame(&mut self, incoming: IncomingFrame, hold_ms: f64) {
        let handoff_us = incoming.received_at.elapsed().as_micros() as u64;
        if self.network_video_active() {
            let seq = incoming.sequence as u16;
            if !accepts_decode(self.stream.last_decode, seq) {
                return;
            }
            self.stream.picked(seq);
            self.stream.first_decode.get_or_insert(incoming.received_at);
            self.stream.handoff_us = self.stream.handoff_us.max(handoff_us);
        }
        let decoded = (incoming.width, incoming.height);
        let (width, height) = if self.network_video_active() {
            self.stream.display_size(decoded)
        } else {
            decoded
        };
        let fmt = incoming.pixel_format;

        self.current_frame = Some(ActiveVideoFrame {
            decoded_size: decoded,
            pixel_buffer: incoming.pixel_buffer.0,
            sequence: incoming.sequence,
            width,
            height,
            pixel_format: fmt,
            has_iosurface: incoming.has_iosurface,
            capture_to_ui_us: handoff_us,
            pts_us: incoming.pts_us,
            hold_ms,
        });
        self.presented_frames = self.presented_frames.wrapping_add(1);
        self.render_fps_frames += 1;
        let elapsed = self.render_fps_start.elapsed().as_secs_f64();
        if elapsed >= 0.5 {
            self.render_fps = self.render_fps_frames as f64 / elapsed;
            self.render_fps_start = Instant::now();
            self.render_fps_frames = 0;
        }

        if !self.video_signal.has_signal() {
            let dev_name = if self.video_router.network_video_active {
                self.session_host()
                    .map(|h| tr::network_video_from(&h.host_name))
                    .unwrap_or_else(|| tr::network_video().to_string())
            } else {
                self.active_video_device()
                    .map(|d| d.name.clone())
                    .unwrap_or_else(|| tr::capture_card().to_string())
            };
            self.video_signal = VideoSignal::Signal {
                device_name: dev_name,
                width,
                height,
                fps: if self.capture_fps > 0.5 {
                    self.capture_fps
                } else {
                    60.0
                },
                pixel_format: format_fourcc(fmt),
            };
            if !self.network_video_active() {
                let msgs = self.input_controller.set_video_signal_active(true);
                self.send_control(msgs);
                self.sync_native_control_hooks();
            }
        } else if let VideoSignal::Signal {
            width: ref mut sw,
            height: ref mut sh,
            fps: ref mut sfps,
            ..
        } = self.video_signal
        {
            *sw = width;
            *sh = height;
            if self.capture_fps > 0.5 {
                *sfps = self.capture_fps;
            }
        }
    }

    fn pause_video(&mut self, keep_epoch: Option<u32>) {
        self.reset_video(keep_epoch, None);
    }

    fn reset_video(&mut self, keep_epoch: Option<u32>, desktop: Option<u32>) {
        let hold = self.stream.same_desktop(self.input_controller.video_epoch, desktop);
        self.preview.clear();
        self.stream.invalidate();
        self.sync_cursor_visibility();
        self.bridge.discard_video(keep_epoch);
        if let Some(ep) = keep_epoch {
            self.video_pacer.retain_epoch(ep);
        } else {
            self.video_pacer.clear();
        }
        self.av_sync.lock().on_video_epoch_change(keep_epoch);
        self.stream.holding = hold && self.current_frame.is_some();
        if !hold {
            self.current_frame = None;
            self.video_signal = Self::armed_network_video_signal();
        }
        let primary = self.shared_video.primary_slot();
        let mut slot = primary.lock();
        if slot.decoded_ltr.map(|(epoch,_)|epoch)!=keep_epoch {slot.decoded_ltr=None;}
        if let Some(ep) = keep_epoch {
            slot.pending.retain(|f| (f.sequence >> 16) as u32 == ep);
        } else {
            slot.pending.clear();
        }
        drop(slot);
        if !hold { self.pause_network_input(); }
    }

    fn pause_network_input(&mut self) {
        self.input_since = Instant::now();
        self.input_controller.video_epoch = None;
        let msgs = self.input_controller.set_video_signal_active(false);
        self.send_control(msgs);
        self.sync_native_control_hooks();
    }

    pub(super) fn set_session_visible(&mut self, visible: bool) {
        let active = self.network_video_active();
        self.av_sync.lock().set_window_hidden(!visible);
        if !visible {
            // A hidden / miniaturised window cannot hold the pointer. Drop
            // the last in-video position so the local cursor is restored
            // instead of staying hidden behind the hidden window.
            self.cursor_state.clear_pointer();
            self.video_pacer.clear();
        }
        match self.stream.set_visible(visible, active) {
            Some(VideoAction::Stop) => {
                self.stream.note_suspension();
                self.input_controller.hide_picture();
                self.pause_video(None);
                self.stream.clear_source();
                self.network_video_bitrate_mbps = 0.;
                // ReleaseAllInput also removes unsent input from the priority queue.
                self.host_client
                    .send_batch(self.input_controller.release_all("window_hidden"));
                self.host_client
                    .send(WireMessage::v1(MessageBody::StopStream(StopStream {
                        stream_id: 0,
                    })));
                // Audio has its own lifetime on the Host, so stop it
                // explicitly before clearing the active flag; a later
                // flag-gated stop would be skipped. Drop the client-side
                // state too, so resume starts a fresh stream instead of
                // believing the old one is still active.
                self.stop_network_audio_stream();
                self.video_router.network_audio_active = false;
                self.requested_audio = None;
                self.actual_audio = None;
            }
            Some(VideoAction::Start) => self.resume_visible_video(),
            None => {}
        }
        if !visible {
            self.sync_native_control_hooks();
        }
    }

    fn resume_visible_video(&mut self) {
        self.pause_video(None);
        self.stream.clear_source();
        self.network_video_status_note = None;
        self.stream.pending_audio = self.host_supports_audio_stream;
        self.request_network_video();
    }

    fn recover_video(&mut self, cause: Request) {
        if !self.network_video_active() || !self.stream.can_recover(cause) {
            return;
        }
        let Some((h,_)) = self.stream.health else {return;};
        if !self.stream.request(cause) {return;}
        let decoded_ltr = if self.stream.hevc_recovery && matches!(cause,Request::Gap(_)) {
            self.shared_video.primary_slot().lock().decoded_ltr
                .filter(|(epoch,_)| *epoch==h.epoch).map(|(_,seq)|seq)
        } else { None };
        if self.stream.hevc_recovery {
            // Retain the DPB and any newer IDR that raced its health notice.
            // The Host fences failed decoders with a fresh codec generation.
            if matches!(cause,Request::Decoder) {
                self.shared_video.primary_slot().lock().decoded_ltr=None;
            }
            self.stream.holding=self.current_frame.is_some();
        } else if self.stream.rejected != Some(h.epoch) {
            self.stream.rejected = Some(h.epoch);
            self.reset_video(None, h.input_epoch);
            self.network_video_status_note = Some(tr::picture_stalled().into());
        }
        self.host_client.send(WireMessage::v1(MessageBody::RequestIdr(RequestIdr {
            stream_id: 0,
            epoch:self.stream.hevc_recovery.then_some(h.epoch),
            decoded_ltr,
            reason: "video_unavailable".into(),
        })));
    }

    fn sample_video(&mut self, metrics: crate::bridge::DecoderMetrics) {
        let rtt = match self.lifecycle.host_link {
            HostLink::Connected { quality, .. } => quality.rtt_ms,
            _ => None,
        };
        let (submitted, decoded, dropped) = {
            let primary = self.shared_video.primary_slot();
            let slot = primary.lock();
            (slot.submitted_frames, slot.received_frames, slot.dropped_frames)
        };
        self.received_frames = decoded;
        self.dropped_frames = dropped;
        self.stream.sample(
            submitted,
            decoded,
            dropped,
            metrics,
            rtt,
            self.network_video_encoder.as_deref(),
            self.sync_snapshot,
        );
        if let Some(load) = self.stream.take_decoder_load()
            && self.host_video_policy
            && self.host_limits.max_fps.is_some()
            && self.stream.decoder_limit.observe(load)
        {
            self.send_video_policy();
        }
    }

    fn on_periodic_tick(&mut self, ticks: u64) {
        self.pending_power_off.expire(Instant::now());
        if self.network_video_active() {
            self.sync_cursor_visibility();
            if let Some(ack) = self.stream.receipt() {
                self.host_client
                    .send(WireMessage::v1(MessageBody::VideoPresented(ack)));
                if self.stream.caught_up() {self.stream.holding = false;}
                if !self.input_controller.video_signal_active && let Some(token) = self.stream.input_token(ack) {
                    self.input_since = Instant::now();
                    self.input_controller.video_epoch = Some(token);
                    let msgs = self.input_controller.set_video_signal_active(true);
                    self.send_control(msgs);
                    self.sync_native_control_hooks();
                }
            } else if self.is_session_open()
                && !self.stream.legacy
                && ((!self.stream.desktop_input && self.input_controller.video_signal_active) || self.stream.stalled())
            {
                if self.stream.caught_up() {
                    if !self.stream.desktop_input && self.input_controller.video_signal_active {
                        self.pause_network_input();
                    }
                } else {
                    self.recover_video(Request::Watchdog);
                }
            }
            let now = Instant::now();
            let now_mac_ns = NativeBridge::mach_now_ns();
            let audio_obs = self.bridge.network_audio_clock_snapshot();
            let classified = self.mode_classifier.evaluate(
                now,
                !self.stream.visibility.suspended() && self.current_frame.is_some(),
                audio_obs.is_active && !audio_obs.is_muted,
                audio_obs.has_active_signal,
            );
            self.apply_classified_mode(classified, now);
            {
                let mut sync = self.av_sync.lock();
                sync.tick(now, now_mac_ns, audio_obs);
                self.sync_snapshot = sync.snapshot(now, now_mac_ns);
            }
            self.apply_audio_extra_buffer_if_needed();
            if ticks.is_multiple_of(5) {
                self.sample_video(self.bridge.take_video_metrics());
            }
        }
        // 1. Poll local clipboard every 200ms while the session may use it.
        // Plain-text sync stays intact; when authorized and file URLs are on the
        // pasteboard, also publish file clipboard metadata without dumping files eagerly.
        if let Some(held) = self.hold_clipboard() {
            let count = self.local_clipboard.change_count();
            self.offer_local_files(count);
            if self.send_local_copy(&held) {
                self.clipboard_state = ClipboardSyncState::On {
                    last_synced_at: self.clipboard_controller.last_synced_at,
                };
            }
        }
        self.settle_paste();

        // 2. Refresh live audio peak dBFS telemetry every 400ms (2 ticks).
        if ticks % 2 == 0 {
            self.audio_snapshot = self.bridge.audio_snapshot();
            if self.video_router.network_audio_active
                && ticks % 5 == 0
                && std::env::var_os("DESKPANE_AUDIO_TELEMETRY").is_some()
            {
                if let Some(net) = &self.audio_snapshot.network_audio {
                    let (in_db, out_db, lat_ms, underruns, written, read) =
                        match &self.audio_snapshot.telemetry {
                            Some(t) => (
                                t.input_peak_dbfs,
                                t.output_peak_dbfs,
                                t.estimated_total_latency_ms,
                                t.underrun_count,
                                t.input_frames_written,
                                t.output_frames_read,
                            ),
                            None => (-96.0, -96.0, 0.0, 0, 0, 0),
                        };
                    let (vw, vh, (dw, dh)) = self
                        .current_frame
                        .as_ref()
                        .map(|f| (f.width, f.height, f.decoded_size))
                        .unwrap_or_default();
                    eprintln!(
                        "[deskpane-audio] rx_pkts={} decoded={} errs={} lost={} ooo={} rx_pps={:.1} rx_kbps={:.1} in_dbfs={:.1} out_dbfs={:.1} lat_ms={:.1} underruns={} pcm_in={} pcm_out={} muted={} | video={}x{} decoded_size={dw}x{dh} rx_f={} show_f={} fps={:.1} mbps={:.2}",
                        net.rx_packets,
                        net.decoded_packets,
                        net.decode_errors,
                        net.lost_packets,
                        net.out_of_order_packets,
                        net.rx_packets_per_sec,
                        net.rx_bitrate_kbps,
                        in_db,
                        out_db,
                        lat_ms,
                        underruns,
                        written,
                        read,
                        self.audio_snapshot.effective_muted,
                        vw,
                        vh,
                        self.received_frames,
                        self.presented_frames,
                        self.render_fps,
                        self.network_video_bitrate_mbps,
                    );
                }
            }
        }

        // 3. Clear expired release hint.
        if self
            .release_hint_until
            .is_some_and(|until| Instant::now() >= until)
        {
            self.release_hint_until = None;
        }

        // 4. Only retry link failures, with a bounded delay between attempts.
        self.expire_visits();
        self.end_overdue_wait();
        self.host_update.expire(Instant::now());
        let restarting = self.host_update.restarting(self.session_host_id());
        if !self.manual_disconnect
            && let Some(seconds) = self.lifecycle.reconnect_delay(self.auto_reconnect, restarting)
            && self.last_disconnect_at.is_some_and(|t| self.retry_clock.since(t) >= Duration::from_secs(seconds))
        {
            self.last_disconnect_at = None;
            self.retry_desktop(false);
        }
    }

    // MARK: - Bridge Event Handling

    pub(super) fn handle_bridge_event(&mut self, ev: BridgeEvent, _cx: &mut Context<Self>) {
        match ev {
            BridgeEvent::VideoSignal(snap) => {
                if snap.stream_id == 0 {
                    self.apply_video_signal_snapshot(snap);
                }
            }
            BridgeEvent::VideoDevices(devices) => {
                self.update_video_devices(devices);
            }
            BridgeEvent::AudioSnapshot(snap) => {
                // A queued snapshot may belong to the previous device.
                if crate::model::store::DeviceAudio::from(&snap) == self.profile(Surface::Session).audio {
                    self.audio_snapshot = snap;
                }
            }
            BridgeEvent::LocalShortcut(action) => match action.as_str() {
                "release_control" if self.desired_control_state() == ControlState::Controlling => {
                    self.set_control_state(ControlState::ViewOnly);
                    self.resume_on_canvas_click = true;
                    self.push_session_toast(
                        NoticeLevel::Info,
                        tr::input_released(super::chrome::RELEASE_LABEL),
                    );
                }
                "toggle_fullscreen" => {
                    Self::toggle_active_fullscreen(_cx);
                }
                "toggle_controls" => {
                    self.toggle_control_center();
                }
                "toggle_mute" => {
                    self.toggle_audio_mute();
                }
                _ => {}
            },
            BridgeEvent::WindowEvent(kind) => match kind.as_str() {
                "resign_active" => {
                    self.invalidate_remote_cursor();
                    self.set_session_window_focused(false);
                }
                "become_active" => {
                    self.audio_snapshot = self.bridge.audio_snapshot();
                }
                kind if kind.starts_with("cursor_restored_outside_window:") => {
                    if let Some(generation) =
                        kind.rsplit_once(':').and_then(|(_, seq)| seq.parse::<u64>().ok())
                    {
                        self.native_cursor_restored_outside_window(generation);
                    }
                }
                _ => {}
            },
            BridgeEvent::RawKey(raw) => {
                if self.status_open || self.hud_visible || raw.captured < self.input_since {
                    return;
                }
                if self.input_controller.is_forwarding_active() {
                    // Privacy: pass only press/repeat cadence; never pass keycodes or text.
                    self.note_key_activity(raw.pressed, raw.is_repeat);
                }
                {
                    let code = raw.key;
                    let (mut msgs, is_paste) =
                        self.input_controller
                            .handle_key(code, raw.pressed, raw.is_repeat);
                    let held = if is_paste { self.hold_clipboard() } else { None };
                    let stop = if is_paste { self.host_client.text_stop() } else { None };
                    let locked = matches!(stop, Some(TextStop::Locked { .. }));
                    if let Some(stop) = stop && self.clipboard_controller.enabled
                        && !self.access.lease.permitted() && !self.access.barred
                    {
                        // This Host takes nothing but text, and no more of
                        // that, or it paused and we have yet to handle it.
                        let clip = &mut self.clipboard_controller;
                        clip.look_without_access(
                            self.local_clipboard.change_count(), self.local_clipboard.counts_while_off(),
                            stop == TextStop::Locked { only_text: true },
                        );
                        let paste = clip.paste.paste(self.access.lease.generation());
                        if paste != Paste::Now {
                            self.input_controller.withhold_paste(&mut msgs, false);
                            let reason = if let Paste::Refuse(reason) = paste { reason } else { Undelivered::Failed };
                            self.explain_refused_paste(reason, false);
                        }
                    } else if is_paste && (self.access.lease.permitted() || self.access.barred) {
                        let mut uncertain = false;
                        let paste = if let Some(held) = &held {
                            if locked {
                                // Files that the Host knows hold up no paste.
                                let count = self.local_clipboard.change_count();
                                self.offer_local_files(count);
                            }
                            // Sync latest Mac pasteboard immediately before forwarding Ctrl+V!
                            self.send_local_copy(held);
                            self.clipboard_controller.paste.paste(self.access.lease.generation())
                        } else {
                            // The Host may have something older than the user copied.
                            uncertain = self.clipboard_controller.unconfirmed() && !self.cancel_busy_text();
                            Paste::Refuse(Undelivered::Failed)
                        };
                        if paste != Paste::Now {
                            self.input_controller.withhold_paste(&mut msgs, paste == Paste::Wait);
                        }
                        if paste == Paste::Wait {
                            let text = !self.with_images(|images, session| images.is_sending(session));
                            self.clipboard_access().remember_paste(text);
                        }
                        if let Paste::Refuse(reason) = paste {
                            self.explain_refused_paste(reason, uncertain);
                        }
                    }
                    self.host_client.send_batch(msgs);
                }
            }
            BridgeEvent::NetworkNeedIdr(ev) => {
                if ev.stream_id == 0 {
                    if ev.reason == "vt_444_unsupported" && !self.chroma_runtime_fallback {
                        tracing::warn!("macOS VideoToolbox rejected 4:4:4 session; reverting to 4:2:0");
                        self.chroma_runtime_fallback = true;
                        self.send_video_policy();
                    }
                    self.recover_video(Request::Decoder);
                } else {
                    self.remote_app_manager.request_decoder_key(ev.stream_id);
                }
            }
        }
    }

    fn apply_video_signal_snapshot(&mut self, snap: VideoSignalSnapshot) {
        // A decoder signal is not a presentation receipt.
        if self.network_video_active() || snap.device_id.as_deref() == Some(NETWORK_VIDEO_DEVICE_ID)
        {
            return;
        }
        if self
            .video_router
            .should_ignore_bridge_video_event(snap.device_id.as_deref())
        {
            return;
        }
        if snap.device_id.is_none() { return; }
        let prev_active = self.video_signal.has_signal();
        self.video_signal = match snap.kind.as_str() {
            "active" => VideoSignal::Signal {
                device_name: snap
                    .device_name
                    .unwrap_or_else(|| tr::capture_card().to_string()),
                width: snap.width.unwrap_or(0),
                height: snap.height.unwrap_or(0),
                fps: snap.fps.unwrap_or(60.0),
                pixel_format: snap.pixel_format.unwrap_or_else(|| "420f".to_string()),
            },
            "searching" | "signal_lost" | "device_disconnected" | "idle" => {
                self.current_frame = None;
                VideoSignal::NoSignal {
                    device_name: snap.device_name,
                    reason: snap.reason.or(Some(snap.description)),
                }
            }
            "error" => {
                self.current_frame = None;
                VideoSignal::Error(snap.reason.unwrap_or(snap.description))
            }
            _ => self.video_signal.clone(),
        };

        let now_active = self.video_signal.has_signal();
        if prev_active != now_active {
            let msgs = self.input_controller.set_video_signal_active(now_active);
            self.send_control(msgs);
            self.sync_native_control_hooks();
        }
    }

    // MARK: - Host Event Handling

    pub(in crate::ui) fn handle_host_event(&mut self, ev: HostClientEvent, cx: &mut Context<Self>) {
        // After a sleep an answer can come before the next tick.
        self.end_overdue_wait();
        match ev {
            HostClientEvent::Connecting {
                host_id,
                address,
                port: _,
            } => {
                // This dial may have been stopped before its event arrived.
                if !self.host_link().is_connecting()
                    || self.session_host_id() != Some(&host_id)
                    || !self.lifecycle.on_host_connecting(&host_id)
                {
                    return;
                }
                self.push_notice(NoticeLevel::Info, tr::connecting_to_host(&address));
            }
            HostClientEvent::Connected {
                session_id,
                host_id,
                transport,
                mut welcome,
                routes,
            } => {
                if !self.host_client.is_current_session(session_id) { return; }
                if self.is_session_open() && self.session_host_id() != Some(&host_id) { return; }
                if self.lifecycle.on_host_connected(&host_id, transport).is_some() {
                    self.host_client.disconnect();
                    return;
                }
                if !self.host_update.connected(session_id, &host_id, &welcome.host_id,
                    welcome.capabilities.host_update.clone().filter(|v| !v.is_empty() && v.len() <= 128))
                {
                    // The recovery deadline elapsed during this handshake.
                    // Do not adopt its routes, desktop state or control grant.
                    self.host_client.disconnect();
                    self.lifecycle.on_host_disconnected(tr::host_update_unverified().into());
                    self.last_disconnect_at = None;
                    return;
                }
                self.host_routes(routes);
                // A new session supersedes any earlier power expectation.
                self.pending_power_off.clear_for(&host_id);
                self.power_capable_by_host.insert(host_id.clone(), welcome.capabilities.power);
                self.pairings.set_power_capable(&host_id, welcome.capabilities.power);
                if let Some(interfaces) = &welcome.physical_interfaces {
                    // Refresh on every connection: a Host may have gained
                    // or lost a network interface since pairing. The change
                    // counts in the Pairings view at once and is saved by
                    // its writer; `change_written` then refreshes the list.
                    self.pairings.set_wake_interfaces(&host_id, interfaces);
                }
                let host = self.store_data.hosts.iter().find(|host| host.host_id == host_id);
                if let Some(name) = host.and_then(|host| missing_name(host, &welcome.host_name)) {
                    self.change_pairings(name);
                }
                self.pairings.retry_off();
                self.last_connect_error = None;
                self.visit_connected(&host_id);
                self.host_online(&host_id, None);
                self.fetch_previews(cx);
                if crate::model::store::is_visit(&host_id) {
                    // A visitor only sees and controls the desktop.
                    let caps = &mut welcome.capabilities;
                    caps.clipboard_text = false;
                    caps.gamepad = false;
                    caps.virtual_display = false;
                    caps.host_update = None;
                }
                self.preview.connected();
                self.desktop_access = DesktopAccess::negotiated(&welcome.capabilities, !welcome.displays.is_empty());
                if !self.desktop_access.input {
                    self.lifecycle.desired_control_state = ControlState::ViewOnly;
                    self.session_mode_was_control = false;
                    self.resume_on_canvas_click = false;
                    self.release_hint_until = None;
                }
                self.host_control_enabled = self.desktop_access.input_enabled(welcome.control_enabled);
                self.input_controller.forward_meta = !cfg!(target_os = "macos") || welcome.capabilities.macos_keyboard;
                self.host_control_paused = false;
                self.stream.legacy = !welcome.capabilities.video_visibility;
                self.stream.desktop_input = welcome.capabilities.desktop_input;
                self.stream.hevc_recovery = welcome.capabilities.hevc_recovery;
                self.stream.adaptive_encoding = welcome.capabilities.adaptive_encoding;
                self.stream.adaptive_encoding_steps = welcome.capabilities.adaptive_encoding_steps;
                self.local_pcm = false;
                self.remote_pcm = false;
                self.host_scene = welcome.capabilities.host_scene;
                self.host_gamepad = welcome.capabilities.gamepad;
                self.gamepad_task = welcome.capabilities.gamepad.then(|| Self::gamepad_task(cx));
                self.mode_classifier.use_host(self.host_scene);
                self.app_scene = None;
                self.host_video_policy = welcome.capabilities.video_policy;
                self.host_virtual_display = welcome.capabilities.virtual_display;
                self.vd_log = virtual_display_log::SessionLog::start(self.host_virtual_display, &welcome.displays);
                self.host_office_chroma_444 = welcome.capabilities.office_chroma_444;
                self.host_local_synced_cursor = welcome.capabilities.local_synced_cursor;
                self.chroma_runtime_fallback = false;
                self.network_video_chroma = None;
                self.network_video_chroma_reason = None;
                self.network_video_encoder_diagnostics = None;
                self.virtual_display = None;
                self.followed_virtual_id = None;
                self.pending_follow_virtual_id = None;
                self.vd_auto_apply.reset();
                self.host_limits = HostLimits::from(&welcome.capabilities);
                self.host_supports_video_stream =
                    self.desktop_access.available && transport == TransportKind::Iroh && welcome.capabilities.video_stream;
                self.host_supports_audio_stream =
                    self.desktop_access.available && transport == TransportKind::Iroh && welcome.capabilities.audio_stream;
                self.remote_displays = welcome.displays.clone();
                self.cached_displays_by_host
                    .insert(host_id.clone(), welcome.displays);
                if self.awaiting_desktop && !self.desktop_access.available {
                    self.exit_desktop_session("no_shared_display", cx);
                    self.push_notice(NoticeLevel::Info, tr::no_shared_desktop_terminal().into());
                    return;
                }

                let saved_display_id = self
                    .host(&host_id)
                    .and_then(|h| h.selected_display_id.clone());
                let welcome_sel_id = welcome.selected_display.as_ref().map(|d| d.id.as_str());
                let (effective_disp, send_disp) = resolve_display_selection_on_connect(
                    saved_display_id.as_deref(),
                    welcome_sel_id,
                    &self.remote_displays,
                );
                self.selected_display_id = effective_disp;
                if let Some(disp_id) = send_disp {
                    self.host_client
                        .send(WireMessage::v1(MessageBody::SelectDisplay(SelectDisplay {
                            display_id: disp_id,
                        })));
                }

                let saved_clip = self
                    .host(&host_id)
                    .map(|h| h.clipboard_enabled)
                    .unwrap_or(welcome.clipboard_enabled);

                let supported = self.desktop_access.clipboard;
                let saved_clip = supported && saved_clip;
                let change_count = if supported {
                    self.local_clipboard.change_count()
                } else {
                    0
                };
                self.clipboard_controller
                    .set_session_connected(supported, saved_clip, change_count);
                self.file_clipboard_controller.reset();
                // Welcome tells what works now, not what the Host has saved.
                // Its bridge may be back at any time, so always repeat a local
                // close. It has to go out before anything below takes control.
                if supported && (!saved_clip || !welcome.clipboard_enabled
                    || welcome.capabilities.clipboard_policy == Some(0))
                {
                    if let Some(msg) = self.clipboard_controller.set_enabled(saved_clip, change_count) {
                        self.host_client.send(msg);
                    }
                }
                self.clipboard_state = if saved_clip {
                    ClipboardSyncState::On {
                        last_synced_at: None,
                    }
                } else {
                    ClipboardSyncState::Off
                };

                self.input_controller.display_paused = false;
                let msgs = self
                    .input_controller
                    .set_host_state(self.desktop_access.input, self.host_control_enabled);
                self.host_client.send_batch(msgs);

                self.access.observed_control = welcome.capabilities.text_control_epoch
                    .filter(|&epoch| self.host_control_enabled && epoch != 0)
                    .map(|epoch| (session_id, epoch));
                // Sync desired control state to Host.
                let want_control = self.desktop_access.input
                    && self.lifecycle.desired_control_state == ControlState::Controlling;
                let ctrl_msgs = self.input_controller.sync_user_control(want_control);
                self.send_control(ctrl_msgs);
                if want_control {
                    self.release_hint_until = Some(Instant::now() + Duration::from_secs(3));
                }

                if self.session_started_at.is_none() {
                    self.session_started_at = Some(Instant::now());
                }
                self.session_toast = None;
                if let Some(text) = self.arrival.take() {
                    self.push_session_toast(NoticeLevel::Success, text);
                }
                let path_label = self
                    .host(&host_id)
                    .map(|h| h.connection_path_label())
                    .unwrap_or_else(|| transport.label());
                self.push_notice(
                    NoticeLevel::Success,
                    tr::connected_to(&welcome.host_name, path_label),
                );
                match self.video_router.on_host_connected(
                    transport,
                    self.host_supports_video_stream,
                    self.host_supports_audio_stream,
                    self.external_capture_card_count(),
                ) {
                    HostConnectedVideoAction::StartNetworkStream { start_audio } => {
                        self.start_active_network_video_stream(start_audio);
                    }
                    HostConnectedVideoAction::WarnHostUnsupported => {
                        self.push_session_toast(
                            NoticeLevel::Warning,
                            tr::connected_no_network_video(),
                        );
                        self.sync_native_control_hooks();
                    }
                    HostConnectedVideoAction::KeepLocal => {
                        self.reset_stream_cursor();
                    }
                }
                if self.awaiting_desktop {
                    self.show_session_window(cx);
                }
            }
            HostClientEvent::RttUpdated { session_id, quality } => {
                if self.host_client.is_current_session(session_id)
                    && let HostLink::Connected { quality: slot, .. } = &mut self.lifecycle.host_link
                {
                    *slot = quality;
                }
            }
            HostClientEvent::DisplayStateChanged(ds) => {
                self.vd_log.displays(&ds.displays);
                let moved = self.selected_display_id != ds.selected_display_id;
                self.remote_displays = ds.displays.clone();
                if let Some(host_id) = self.lifecycle.active_host_id.clone() {
                    self.cached_displays_by_host.insert(host_id, ds.displays);
                }
                self.selected_display_id = ds.selected_display_id;
                let msgs = self.input_controller.release_all("display_changed");
                self.host_client.send_batch(msgs);
                // If VirtualDisplayStatus arrived before DisplayStateChanged listed the new ID, follow it now.
                if let Some(pending_id) = self.pending_follow_virtual_id.clone()
                    && self.remote_displays.iter().any(|d| d.id == pending_id)
                {
                    self.pending_follow_virtual_id = None;
                    self.followed_virtual_id = Some(pending_id.clone());
                    if self.selected_display_id.as_deref() != Some(&pending_id) {
                        self.follow_remote_display(pending_id);
                        return;
                    }
                }
                // The Host chose another display, such as the virtual one or
                // the main display after it was removed: stream that one.
                // Stop the previous stream explicitly: a capture
                // replacement does not end a relay audio stream, and
                // a failed reopen must not leave it running.
                if moved && self.video_router.network_video_active {
                    self.stop_network_audio_stream();
                    self.start_active_network_video_stream(restart_audio_after_display_change(
                        self.host_supports_audio_stream,
                        self.profile(Surface::Session).audio.muted,
                    ));
                }
            }
            HostClientEvent::HostUpdateStatus(session, status) => {
                if self.host_client.is_current_session(session) {
                    self.report_host_update(status);
                }
            }
            HostClientEvent::VirtualDisplayStatus(session, status) => {
                use deskpane_protocol::VirtualDisplayState as State;
                if !self.host_client.is_current_session(session) {
                    return;
                }
                self.vd_log.status(&status);
                let advance = self.vd_auto_apply.observe_status(&status);
                let follow = (status.state == State::Active && !self.vd_auto_apply.manually_closed())
                    .then(|| status.display_id.clone()).flatten();
                if let Some(id) = follow.filter(|id| self.followed_virtual_id.as_ref() != Some(id)) {
                    if self.remote_displays.iter().any(|d| d.id == id) {
                        self.pending_follow_virtual_id = None;
                        self.followed_virtual_id = Some(id.clone());
                        if self.selected_display_id.as_deref() != Some(&id) {
                            self.follow_remote_display(id);
                        }
                    } else {
                        self.pending_follow_virtual_id = Some(id);
                    }
                }
                if matches!(status.state, State::Off | State::Unavailable) {
                    self.followed_virtual_id = None;
                    self.pending_follow_virtual_id = None;
                }
                if status.state == State::Failed
                    && let Some(reason) = status.reason.as_deref()
                {
                    self.push_session_toast(NoticeLevel::Warning, tr::peer_message(reason).to_owned());
                }
                if let Some(warning) = crate::model::virtual_display::no_display_warning(&status) {
                    self.push_session_toast(NoticeLevel::Warning, warning);
                }
                self.virtual_display = Some(status);
                if advance {
                    self.maybe_auto_apply_virtual_display();
                }
            }
            event @ (HostClientEvent::ControlStateChanged(..)
                | HostClientEvent::ClipboardUpdate(..) | HostClientEvent::ClipboardAck(..)) => {
                let Some(cs) = self.text_event(event) else { return };
                let displays_changed = !cs.active && cs.reason == "display_changed";
                if !cs.active && cs.reason == "host_paused" {
                    self.host_control_paused = true;
                    self.protected_preview();
                } else if !displays_changed {
                    self.host_control_paused = false;
                }
                if displays_changed {
                    self.push_session_toast(NoticeLevel::Info, tr::displays_changed_input_paused().to_owned());
                } else if !cs.active {
                    self.push_session_toast(
                        NoticeLevel::Warning,
                        tr::remote_paused_input(tr::peer_message(&cs.reason)),
                    );
                } else {
                    self.maybe_auto_apply_virtual_display();
                }
                self.sync_native_control_hooks();
                // A grant change flips whether the Host cursor may be
                // suppressed; reconcile capture and presentation.
                self.reconcile_cursor_mode();
            }
            HostClientEvent::ClipboardPolicyChanged(id) => {
                if self.host_client.is_current_session(id) {
                    self.sync_clipboard_access();
                }
            }
            HostClientEvent::ClipboardImageOffer(id, arrival, offer) => {
                if !self.host_client.is_current_session(id) { return; }
                let Some(held) = self.hold_clipboard() else { return };
                let sent = self.with_images(|images, session| images.offered(session, &held, arrival, offer));
                self.note_sent(sent);
            }
            HostClientEvent::ClipboardImageReady(id, update_id, image) => {
                if !self.host_client.is_current_session(id) { return; }
                // This drops an image whose permission ended.
                let Some(held) = self.hold_clipboard() else {
                    self.with_images(|images, session| images.failed(session, &update_id, ImageProblem::Failed));
                    return;
                };
                let (sent, written) =
                    self.with_images(|images, session| images.ready(session, &held, id, &update_id, &image));
                self.note_sent(sent);
                if written {
                    self.note_synced();
                }
            }
            HostClientEvent::ClipboardImageAck(id, ack) => {
                if !self.host_client.is_current_session(id) { return; }
                self.with_images(|images, session| images.answered(session, &ack));
                self.settle_paste();
                if self.clipboard_state.is_on() {
                    self.note_synced();
                }
            }
            HostClientEvent::ClipboardImageFailed(id, update_id, problem) => {
                if !self.host_client.is_current_session(id) { return; }
                if self.with_images(|images, session| images.failed(session, &update_id, problem)) {
                    self.push_session_toast(NoticeLevel::Warning, tr::copied_image_too_large());
                }
                self.settle_paste();
            }
            HostClientEvent::FileClipboardState(id, grant) => {
                if !self.host_client.is_current_session(id) { return; }
                let Some(grant) = grant.filter(|grant| grant.has_changed().is_ok()) else {
                    // A withdrawal ends the grant itself. If ours is good, it
                    // is newer than this: another session had its turn since.
                    if !self.file_clipboard_controller.is_authorized() {
                        self.file_clipboard_controller.reset();
                    }
                    return;
                };
                self.file_clipboard_controller.reset();
                if self.desktop_access.clipboard && self.clipboard_controller.enabled
                    && self.host_control_enabled && self.input_controller.user_control_enabled
                {
                    self.file_clipboard_controller.confirm(grant, self.local_clipboard.change_count());
                    #[cfg(windows)]
                    self.clipboard_access().sync_formats();
                }
            }
            HostClientEvent::FileClipboardUpdate(id, grant, update) => {
                if !self.host_client.is_current_session(id) { return; }
                // It can be from before another session had the clipboard.
                let Some(_held) = self.hold_clipboard() else { return };
                if grant.has_changed().is_err() { return; }
                #[cfg(windows)]
                if !self.file_clipboard_controller.grant().is_some_and(|active| {
                    active.is_live() && active.signal.same_channel(&grant)
                }) {
                    return;
                }
                if !self.desktop_access.clipboard || !self.file_clipboard_controller.is_authorized() {
                    return;
                }
                if let Some(ack_msg) = self.file_clipboard_controller.handle_remote_update(&update) {
                    if let Some(grant) = self.file_clipboard_controller.grant() {
                        self.host_client.send_file_clipboard(grant, ack_msg);
                    }
                    self.clipboard_state = ClipboardSyncState::On {
                        last_synced_at: self.file_clipboard_controller.last_synced_at,
                    };
                    // An image of ours gives way to files as well.
                    self.clipboard_controller.host_has_other();
                    self.with_images(|images, session| images.give_way(session, true));
                }
            }
            HostClientEvent::FileClipboardAck(id, ack) => {
                if !self.host_client.is_current_session(id) { return; }
                self.file_clipboard_controller.handle_host_ack(&ack);
                self.clipboard_controller.paste.files_answered(&ack.update_id, ack.applied);
            }
            HostClientEvent::VideoTrace(host,rows) => self.stream.trace(host,rows),
            HostClientEvent::VideoGap(epoch) => self.recover_video(Request::Gap(epoch)),
            HostClientEvent::VideoRequestWritten { started, written, connect_to_welcome_ms } => {
                self.stream.request_written(started, written, connect_to_welcome_ms);
            }
            HostClientEvent::VideoHealth(h, at, input, session) => {
                if !self.host_client.is_current_session(session) { return; }
                let mut h = *h;
                if h.ordinary == Some(false) {
                    self.protected_preview();
                }
                let preview = h.preview.take();
                self.preview.clear();
                if let Some(win) = h.window {
                    self.video_pressure
                        .record_video_sample(win.queue_max_us, win.peak_bytes as u64, win.idrs > 0);
                }
                if self.network_video_active()
                    && !self.stream.legacy
                    && !self.stream.visibility.suspended()
                {
                    if self
                        .stream
                        .health
                        .is_none_or(|(old, _)| {
                            old.epoch != h.epoch || old.input_epoch != h.input_epoch || (old.latest.is_some() && h.latest.is_none())
                        })
                    {
                        self.reset_video(Some(h.epoch), h.input_epoch);
                    }
                    self.stream.update(h, at, input);
                    if let Some(seq) = h.latest {
                        let eligible = preview.filter(|_| self.preview_permitted(session));
                        self.preview.report(eligible, session, h.epoch, seq, at);
                    }
                    // The bounded control queue can evict messages. Reconcile the
                    // peer echo on stats windows, including after a reconnect.
                    if h.window.is_some_and(|w| w.policy != Some(self.video_policy())) {
                        self.send_video_policy();
                    }
                    self.consume_latest_frame();
                    if h.repair && self.stream.hevc_recovery {
                        self.recover_video(Request::Gap(h.epoch));
                    }
                } else if let Some(seq) = h.latest {
                    self.preview.report(None, session, h.epoch, seq, at);
                }
            }
            HostClientEvent::VideoStreamStatus(status) => {
                if status.stream_id == 0 && self.network_video_active() {
                    if status.state == VideoStreamState::SecureDesktopProtected {
                        self.protected_preview();
                    }
                    if self.stream.visibility.suspended() {
                        if status.state == VideoStreamState::Stopped
                            && status.reason.as_deref() == Some("stopped_by_client")
                            && self.stream.visibility.stopped() == Some(VideoAction::Start)
                        {
                            self.resume_visible_video();
                        }
                        return;
                    }
                    if !matches!(
                        status.state,
                        VideoStreamState::Running | VideoStreamState::Starting
                    ) {
                        // Health and status are ordered on the same control stream.
                        // A desktop boundary has already revoked the token here.
                        let desktop = self.stream.health.and_then(|(h, _)| h.input_epoch);
                        self.input_controller.picture_failed();
                        self.reset_video(None, desktop);
                        self.sync_clipboard_access();
                        self.stream.clear_source();
                        self.network_video_chroma = None;
                        self.network_video_chroma_reason = None;
                        self.network_video_encoder_diagnostics = None;
                    }
                    if let Some(codec) = status.codec {
                        self.network_video_codec = Some(codec);
                    }
                    if let Some(enc) = status.encoder_name {
                        self.network_video_encoder = Some(enc);
                    }
                    if status.state == VideoStreamState::Running {
                        // Running may be delayed or describe a frame that never arrives.
                        self.stream.desktop_size = status.width.zip(status.height);
                        self.network_video_chroma = status.chroma;
                        self.network_video_chroma_reason = status.chroma_reason;
                        self.network_video_encoder_diagnostics = status.encoder_diagnostics.clone();
                    } else if let Some(diag) = status.encoder_diagnostics.clone() {
                        self.network_video_encoder_diagnostics = Some(diag);
                    }
                    match status.state {
                        VideoStreamState::Starting => {
                            if !self.stream.desktop_input && self.input_controller.video_signal_active {
                                self.pause_video(None);
                            }
                        }
                        VideoStreamState::Running => {
                            self.stream.running(status.fps);
                            {
                                let mut sync = self.av_sync.lock();
                                sync.set_protected_desktop(false);
                                sync.set_video_active(true);
                            }
                            self.consume_latest_frame();
                            if self.stream.legacy {
                                self.push_session_toast(
                                    NoticeLevel::Warning,
                                    tr::update_host_for_control(),
                                );
                            }
                            self.network_video_status_note = None;
                        }
                        VideoStreamState::SecureDesktopProtected => {
                            // The empty canvas owns this transient message. A session
                            // toast outlives the outage and used to obscure recovered video.
                            self.av_sync.lock().set_protected_desktop(true);
                            self.video_pacer.clear();
                            let reason = status.reason.as_deref().unwrap_or_default();
                            let category = self.stream.unavailable(reason);
                            self.network_video_status_note = Some(if reason.starts_with("deskpane:encoder_") {
                                tr::peer_message(reason).to_owned()
                            } else {
                                category.message().to_owned()
                            });
                        }
                        VideoStreamState::Unsupported => {
                            let reason = status
                                .reason
                                .map(|s| tr::peer_message(&s).to_owned())
                                .unwrap_or_else(|| tr::video_mode_unsupported().to_string());
                            self.network_video_status_note = Some(reason.clone());
                            self.push_session_toast(NoticeLevel::Warning, reason);
                        }
                        VideoStreamState::Error => {
                            let reason = status
                                .reason
                                .map(|s| tr::peer_message(&s).to_owned())
                                .or_else(|| {
                                    status
                                        .encoder_diagnostics
                                        .as_ref()
                                        .and_then(|d| d.last_failure.as_ref())
                                        .map(|f| tr::peer_message(&f.diagnostic_id).to_owned())
                                })
                                .unwrap_or_else(|| tr::video_encoder_fault().to_string());
                            self.network_video_status_note = Some(reason.clone());
                            self.push_session_toast(NoticeLevel::Error, reason);
                        }
                        VideoStreamState::Stopped => {
                            if self.video_router.network_video_active {
                                self.network_video_bitrate_mbps = 0.0;
                            }
                        }
                    }
                }
            }
            HostClientEvent::AppScene(state) => {
                self.app_scene = (self.network_video_active() && state.token != 0).then_some(state);
            }
            HostClientEvent::SceneChanged(scene) => {
                if self.network_video_active() {
                    let next = self.mode_classifier.from_host(scene);
                    self.apply_classified_mode(next, Instant::now());
                }
            }
            HostClientEvent::PcmAvailable(ok) => {
                self.remote_pcm = ok;
                self.refresh_audio_format();
            }
            // Left over from a stream that has been replaced or stopped.
            HostClientEvent::AudioStreamStatus(status)
                if status.stream_id != self.audio_stream_id
                    || !self.video_router.network_audio_active => {}
            HostClientEvent::AudioStreamStatus(status) => match status.state {
                AudioStreamState::Starting | AudioStreamState::Running => {
                    self.actual_audio = if status.state == AudioStreamState::Running {
                        status.codec.map(|codec| {
                            let channels = match status.channels {
                                Some(2) => tr::stereo(),
                                Some(1) => tr::mono(),
                                _ => "",
                            };
                            format!("{} · {} kHz {channels} · {} kbps", codec.label(),
                                status.sample_rate.unwrap_or_default() / 1000,
                                status.bitrate_bps.unwrap_or_default() / 1000)
                        })
                    } else { None };
                    self.network_audio_status_note = status.device_name;
                    self.audio_snapshot = self.bridge.audio_snapshot();
                }
                AudioStreamState::Unsupported => {
                    self.video_router.network_audio_active = false;
                    self.actual_audio = None;
                    let reason = status
                        .reason
                        .map(|s| tr::peer_message(&s).to_owned())
                        .unwrap_or_else(|| tr::network_audio_unsupported().to_string());
                    self.network_audio_status_note = Some(reason.clone());
                    self.push_session_toast(NoticeLevel::Warning, reason);
                }
                AudioStreamState::Error => {
                    self.video_router.network_audio_active = false;
                    self.requested_audio = None;
                    self.actual_audio = None;
                    let reason = status
                        .reason
                        .map(|s| tr::peer_message(&s).to_owned())
                        .unwrap_or_else(|| tr::network_audio_fault().to_string());
                    self.network_audio_status_note = Some(reason.clone());
                    self.push_session_toast(NoticeLevel::Warning, reason);
                }
                AudioStreamState::Stopped => {
                    self.actual_audio = None;
                    self.network_audio_status_note = None;
                }
            },
            HostClientEvent::NetworkVideoMetrics { stream_id, metrics } => {
                if stream_id == 0 && self.video_router.network_video_active {
                    if let Some(codec) = metrics.codec {
                        self.network_video_codec = Some(codec);
                    }
                    self.network_video_bitrate_mbps = metrics.bitrate_mbps;
                    self.local_pcm = metrics.pcm_lan;
                    self.refresh_audio_format();
                    self.stream.update_metrics(metrics);
                }
            }
            // This session has been left or replaced since.
            HostClientEvent::HostError { session_id, .. }
            | HostClientEvent::Refused { session_id, .. }
            | HostClientEvent::Disconnected { session_id, .. }
                if !self.host_client.is_current_session(session_id) => {}
            // If fatal, `Disconnected` is next and offers the retry. Until
            // then nothing here may dial again and miss the cleanup below.
            HostClientEvent::HostError { message, fatal, .. } => {
                self.lifecycle.on_host_error(fatal);
                self.preview.clear();
                self.push_notice(NoticeLevel::Error, tr::host_error(&message));
                self.push_session_toast(NoticeLevel::Error, tr::host_error(&message));
            }
            HostClientEvent::Refused { session_id, why } => self.refused(session_id, why),
            HostClientEvent::CodeFinished(id, result, saved) => self.code_finished(id, result, saved, cx),
            HostClientEvent::Disconnected { mut reason, session_id, .. } => {
                let explain = self.explain_end(&mut reason);
                // A power action we sent and the Host accepted explains
                // this disconnect: do not retry it as a link failure. The
                // expectation is bound to this pairing and session, and
                // expires, so a later genuine drop still reconnects.
                let session_host_id = self.session_host_id().map(str::to_owned);
                let expected_power_off = session_host_id.as_deref().and_then(|host_id| {
                    let fingerprint = self.host(host_id).map(|h| h.cert_fingerprint.clone())?;
                    self.pending_power_off.take_if_expected(host_id, &fingerprint, session_id, Instant::now())
                        .map(|action| (host_id.to_owned(), action))
                });
                if let Some((host_id, action)) = &expected_power_off {
                    self.manual_disconnect = true;
                    let name = self.host(host_id).map_or_else(|| host_id.clone(), |h| h.host_name.clone());
                    let message = match action {
                        PowerAction::Shutdown => tr::power_shutting_down(name),
                        PowerAction::Sleep => tr::power_sleeping(name),
                    };
                    self.push_notice(NoticeLevel::Info, message);
                }
                self.host_update.disconnected();
                self.preview.clear();
                self.app_scene = None;
                self.virtual_display = None;
                self.followed_virtual_id = None;
                self.pending_follow_virtual_id = None;
                self.vd_auto_apply.reset();
                self.vd_log = Default::default();
                self.record_active_session_history();
                self.last_disconnect_at = Some(self.retry_clock.now());
                let is_manual = self.manual_disconnect;
                self.host_supports_video_stream = false;
                self.host_supports_audio_stream = false;
                self.video_pacer.clear();
                self.last_applied_audio_extra_ms = 0.0;
                self.mode_classifier.reset_session();
                {
                    let mut sync = self.av_sync.lock();
                    sync.on_disconnected();
                    self.sync_snapshot = sync.snapshot(Instant::now(), 0);
                }
                let (was_net_video, was_net_audio) = self.video_router.on_host_disconnected();
                if was_net_audio {
                    self.network_audio_status_note = None;
                    self.bridge.stop_network_audio();
                    self.audio_snapshot = self.bridge.audio_snapshot();
                }
                if was_net_video {
                    self.pause_video(None);
                    self.network_video_codec = None;
                    self.network_video_encoder = None;
                    self.network_video_chroma = None;
                    self.network_video_chroma_reason = None;
                    self.network_video_encoder_diagnostics = None;
                    self.network_video_bitrate_mbps = 0.0;
                    self.network_video_status_note = None;
                    self.bridge.close_network_video(0);
                    self.current_frame = None;
                }
                self.host_office_chroma_444 = false;
                self.host_local_synced_cursor = false;
                self.reset_stream_cursor();
                self.chroma_runtime_fallback = false;
                if self.video_router.preference == VideoSourcePreference::NetworkIroh {
                    self.current_frame = None;
                    self.video_signal = Self::armed_network_video_signal();
                }
                self.clear_desktop_access();

                if is_manual || !self.lifecycle.session_open {
                    let _ = self.lifecycle.on_host_disconnected(reason);
                    self.lifecycle.host_link = HostLink::Disconnected;
                    self.sync_native_control_hooks();
                    return;
                }

                if self.lifecycle.on_host_disconnected(reason.clone()) && explain {
                    let failed_host_id = self
                        .lifecycle
                        .active_host_id
                        .clone()
                        .or_else(|| self.media_host_id.clone());
                    let host_name = failed_host_id
                        .as_deref()
                        .and_then(|id| self.host(id))
                        .map_or_else(|| "Host".to_owned(), |h| h.host_name.clone());
                    if let Some(hid) = failed_host_id {
                        self.last_connect_error = Some((hid, reason.clone()));
                    }
                    let toast_msg = tr::connect_failed_to(&host_name, &reason);
                    self.push_notice(NoticeLevel::Warning, toast_msg.clone());
                    self.push_session_toast(NoticeLevel::Error, toast_msg);
                }
                if self.awaiting_desktop {
                    // The main window asks about the visitor instead.
                    let guest = self.guest.take();
                    self.exit_desktop_session("desktop_connect_failed", cx);
                    self.guest = guest;
                    if !explain {
                        self.last_connect_error = None;
                    }
                    return;
                }
                self.sync_native_control_hooks();
            }
            HostClientEvent::PairWaiting(id, tag) => {
                if self.pair_generation == id && self.pairing_in_progress {
                    self.pairing_status = Some(Ok(tr::compare_tag(&tag)));
                }
            }
            HostClientEvent::PairFinished(id, res) => {
                if id != self.pair_generation || !self.pairing_in_progress {
                    return;
                }
                self.pairing_in_progress = false;
                match res {
                    Ok(outcome) => self.handle_pair_outcome(outcome),
                    Err(err) => {
                        self.pairing_status = Some(Err(err.clone()));
                        self.push_notice(NoticeLevel::Error, err);
                    }
                }
            }
        }
    }

    fn handle_pair_outcome(&mut self, outcome: PairOutcome) {
        if !outcome.approved {
            let reason = match outcome.reason.as_deref() {
                Some(deskpane_iroh::approval::ROUTE_PENDING) => {
                    tr::route_pending()
                }
                Some(deskpane_iroh::approval::ROUTE_INVALID) => {
                    tr::route_invalid()
                }
                Some(deskpane_iroh::approval::ROUTE_CHANGED) => {
                    tr::route_changed()
                }
                Some(deskpane_iroh::approval::REQUEST_INVALID) => {
                    tr::request_invalid()
                }
                Some("pairing_rejected_by_host") => tr::pairing_rejected(),
                Some("pairing_approval_timeout") => {
                    tr::approval_timeout()
                }
                Some("pairing_approval_unavailable") => {
                    tr::approval_unsupported()
                }
                Some("pairing_cancelled") => tr::request_cancelled(),
                Some("pairing_busy") => tr::pairing_busy(),
                Some("pairing_device_limit") => tr::pairing_device_limit(),
                Some("pairing_save_failed") => tr::pairing_save_failed(),
                Some(text) => text,
                _ => tr::pairing_incomplete(),
            }.to_string();
            self.pairing_status = Some(Err(reason.clone()));
            self.push_notice(NoticeLevel::Warning, reason);
            return;
        }
        let Some(token) = outcome.auth_token.filter(|t| !t.is_empty()) else {
            self.pairing_status = Some(Err(tr::no_auth_token().to_string()));
            return;
        };
        let Some(address) = self
            .pending_pair_target
            .take()
            .and_then(|request| request.target_for(&outcome.host_id))
        else {
            self.pairing_status = Some(Err(tr::pairing_request_stale().into()));
            return;
        };

        let record = PairedHostRecord {
            host_id: outcome.host_id,
            host_name: outcome.host_name,
            address,
            port: 0,
            cert_fingerprint: outcome.cert_fingerprint,
            auth_token: token,
            clipboard_enabled: true,
            selected_display_id: None,
            client_id: None,
            wake_interfaces: outcome.physical_interfaces.unwrap_or_default(),
            power_capable: None,
        };
        self.save_pairing(record, None);
    }

    // MARK: - User Actions

    fn sync_selected_host_standby_prefs(&mut self) {
        if self.is_session_open() {
            return;
        }
        self.remote_displays.clear();
        self.selected_display_id = self.selected_host().and_then(|h| h.selected_display_id.clone());
        self.clipboard_state = if self.selected_host().is_some_and(|h| h.clipboard_enabled) {
            ClipboardSyncState::On { last_synced_at: None }
        } else {
            ClipboardSyncState::Off
        };
    }

    pub fn select_host(&mut self, host_id: String) {
        if self.selected_host_id.as_ref() == Some(&host_id)
            || self.host(&host_id).is_none()
        {
            return;
        }
        if !self.is_session_open() {
            // The main window asked about the Host that it showed before.
            self.guest = None;
        }
        self.selected_host_id = Some(host_id);
        self.sync_selected_host_standby_prefs();
        self.reconcile_standby_preview_for_selected_host();
    }

    fn connect_host_record(&mut self, record: PairedHostRecord, explicit: bool) {
        self.guest = None;
        self.refusal = None;
        self.took_over = std::mem::take(&mut self.take_over);
        let Ok(transport) = self.own_transport(&record.host_id) else {
            self.lifecycle.host_link = HostLink::Error(tr::visit_time_over().into());
            return;
        };
        self.gamepad_task = None;
        self.host_gamepad = false;
        self.manual_disconnect = false;
        self.lifecycle.begin_dial(explicit);
        if explicit {
            self.forget_wait(&record.host_id);
        }
        self.session_toast = None;
        self.last_connect_error = None;
        self.lifecycle.active_host_id = Some(record.host_id.clone());
        self.lifecycle.host_link = HostLink::Connecting;
        // A withdrawal during teardown still belongs to the previous Host.
        self.clipboard_controller.set_session_connected(false, false, 0);
        self.file_clipboard_controller.reset();
        self.sync_clipboard_access();
        self.clipboard_controller.for_host(&record.host_id);
        let expected = self.host_update.expected_identity(Some(&record.host_id));
        let recovering = expected.is_some();
        let frosted_preview = self.legacy_preview(&record);
        self.mcp_desktop_pairing = self.mcp.sessions.pairing_for(&record, &self.store_data.client_id);
        self.previews.session = (!crate::model::store::is_visit(&record.host_id))
            .then(|| record.effective_pairing(&self.store_data.client_id).into_owned());
        let session = self.host_client.connect_desktop(
            record,
            self.store_data.client_id.clone(),
            self.store_data.client_name.clone(),
            Opening {
                explicit,
                frosted_preview,
                expected_update_host: expected,
                take_over: self.took_over,
                transport,
            },
        );
        self.host_update.set_recovery_session(recovering.then_some(session));
    }

    fn connect_host_by_id(&mut self, host_id: &str) {
        self.connect_desktop_by_id(host_id, true);
    }

    fn connect_desktop_by_id(&mut self, host_id: &str, explicit: bool) {
        if let Some(host) = self.host(host_id).cloned() {
            self.connect_host_record(host, explicit);
        }
    }

    pub fn retry_host_connection(&mut self) {
        self.retry_desktop(true);
    }

    fn retry_desktop(&mut self, explicit: bool) {
        let selected_id = self.session_host_id().map(str::to_owned);
        if let Some(SessionCommand::ConnectHost(host_id)) =
            self.lifecycle.retry_connect(selected_id.as_deref())
        {
            self.connect_desktop_by_id(&host_id, explicit);
            self.sync_native_control_hooks();
        }
    }

    fn clear_desktop_access(&mut self) {
        self.mcp_desktop_pairing = None;
        self.previews.session = None;
        self.desktop_access = DesktopAccess::default();
        self.host_control_enabled = false;
        self.host_control_paused = false;
        self.gamepad_task = None;
        self.host_gamepad = false;
        let _ = self.input_controller.set_host_state(false, false);
        self.clipboard_controller.set_session_connected(false, false, 0);
        self.file_clipboard_controller.reset();
        self.sync_clipboard_access();
        self.video_pressure.set_video_inactive();
    }

    pub fn disconnect_host(&mut self) {
        self.visit_left();
        self.host_update = Default::default();
        self.manual_disconnect = true;
        self.stop_network_video_stream("disconnect");
        let msgs = self.input_controller.release_all("disconnect");
        self.host_client.send_batch(msgs);
        self.host_client.disconnect();
        self.host_supports_video_stream = false;
        self.host_supports_audio_stream = false;
        self.clear_desktop_access();
        self.record_active_session_history();
        self.lifecycle.host_link = HostLink::Disconnected;
        self.lifecycle.active_host_id = None;
        // Drop any stale in-video position: the sync below unhides via the
        // disconnected host, and nothing may re-hide on a stale pointer.
        self.cursor_state.clear_pointer();
        self.sync_native_control_hooks();
    }

    fn finish_desktop_session(&mut self, reason: &'static str) -> Option<SessionCommand> {
        self.visit_left();
        self.guest = None;
        self.arrival = None;
        self.host_update = Default::default();
        self.manual_disconnect = true;
        let layout = self.virtual_display_layout();
        // Media stops need a live link. on_exit clears it, and the gamepad
        // relay will not get another poll to send its unplug snapshot.
        self.stop_network_video_stream(reason);
        if self.host_gamepad {
            self.host_client.send(WireMessage::v1(MessageBody::Gamepad(
                deskpane_protocol::GamepadMessage { state: None, video_epoch: None },
            )));
        }
        let (cmd, remove) = crate::model::virtual_display::on_exit(
            &mut self.lifecycle,
            reason,
            self.host_virtual_display && self.host_control_enabled,
            self.virtual_display.as_ref(),
        );
        self.host_client.send_batch(self.input_controller.release_all(reason));
        if remove {
            self.vd_log.request(None);
            self.host_client.disconnect_after_sending(WireMessage::v1(
                MessageBody::VirtualDisplay(deskpane_protocol::VirtualDisplayRequest { mode: None, layout, exit: true }),
            ));
        } else {
            self.host_client.disconnect();
        }
        cmd
    }

    /// Cleanly exits the remote desktop session (by returning to the main window, closing the session window, or leaving from the HUD).
    /// Idempotently disconnects Host, releases remote keys, restores cursor/key-capture hooks,
    /// and returns the app to main-window standby.
    pub fn exit_desktop_session(&mut self, reason: &'static str, cx: &mut Context<Self>) {
        if !self.lifecycle.session_open
            && self.session_window.is_none()
            && matches!(self.lifecycle.host_link, HostLink::Disconnected)
        {
            return;
        }

        // Preserve any last connection failure for concise display in standby, clear on clean exit.
        match &self.lifecycle.host_link {
            HostLink::Error(err) => {
                if let Some(hid) = self
                    .lifecycle
                    .active_host_id
                    .clone()
                    .or_else(|| self.media_host_id.clone())
                {
                    self.last_connect_error = Some((hid, err.clone()));
                }
            }
            HostLink::Connected { .. } => {
                self.last_connect_error = None;
            }
            HostLink::Connecting | HostLink::Disconnected => {}
        }

        self.record_active_session_history();
        let cmd = self.finish_desktop_session(reason);
        self.host_supports_video_stream = false;
        self.host_supports_audio_stream = false;
        if matches!(cmd, Some(SessionCommand::DisconnectHost { .. })) {
            self.push_notice(NoticeLevel::Info, tr::left_desktop().to_string());
        }
        self.virtual_display = None;
        self.followed_virtual_id = None;
        self.pending_follow_virtual_id = None;
        self.vd_auto_apply.reset();
        self.vd_log = Default::default();

        self.clear_desktop_access();
        let _ = self.input_controller.set_user_control_enabled(false);
        let _ = self.input_controller.set_window_focused(false);

        self.session_window = None;
        self.stream.visibility = Default::default();
        self.awaiting_desktop = false;
        self.session_started_at = None;
        self.session_mode_was_control = false;
        self.resume_on_canvas_click = false;
        self.status_open = false;
        self.hud_visible = false;
        self.release_hint_until = None;
        self.session_toast = None;
        self.fullscreen_chrome.on_exit_fullscreen();

        self.cursor_state.reset_for_session_end();

        self.sync_native_control_hooks();
        self.bridge.set_key_capture(false, false);
        self.last_key_capture = (false, self.forward_system_shortcuts);

        self.sync_selected_host_standby_prefs();
        self.reconcile_standby_preview_for_selected_host();
        cx.notify();
    }

    pub fn focus_main_window(&mut self, cx: &mut Context<Self>) {
        if let Some(handle) = self.main_window {
            let ok = handle
                .update(cx, |_, window, _| {
                    super::chrome::restore_main(window);
                })
                .is_ok();
            if !ok {
                self.release_main_window(handle);
            }
        }
    }

    pub fn focus_session_window(&mut self, cx: &mut Context<Self>) -> bool {
        if let Some(handle) = self.session_window {
            let ok = handle
                .update(cx, |_, window, _| {
                    super::chrome::activate(window);
                })
                .is_ok();
            if ok {
                return true;
            }
            self.session_window = None;
        }
        false
    }

    pub fn cancel_pairing(&mut self) {
        self.host_client.cancel_pairing();
        self.pair_generation = self.pair_generation.wrapping_add(1);
        self.pairing_in_progress = false;
        self.pending_pair_target = None;
        self.code_failure = None;
    }

    pub fn open_terminal_window(&mut self, host_id: Option<String>, cx: &mut Context<Self>) {
        let host_id = host_id.or_else(|| self.selected_host_id.clone());
        let Some(host) = host_id
            .as_deref()
            .and_then(|id| self.store_data.hosts.iter().find(|host| host.host_id == id))
            .cloned()
        else {
            self.push_notice(
                NoticeLevel::Info,
                tr::pair_before_terminal().to_string(),
            );
            cx.notify();
            return;
        };

        if let Some(handle) = self.terminal_windows.get(&host.host_id).copied() {
            let alive = handle
                .update(cx, |_, window, _| super::chrome::activate(window))
                .is_ok();
            if alive {
                return;
            }
            self.terminal_windows.remove(&host.host_id);
        }

        let client_id = self.store_data.client_id.clone();
        let client_name = self.store_data.client_name.clone();
        let transport = self.host_client.transport();
        let mcp = self.mcp.clone();
        let controller = cx.entity().clone();
        let map_host_id = host.host_id.clone();
        let bounds = Bounds::centered(None, size(px(1120.0), px(740.0)), cx);
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            window_min_size: Some(size(px(720.0), px(480.0))),
            titlebar: Some(TitlebarOptions {
                title: Some(tr::terminal_window_title(&host.host_name).into()),
                appears_transparent: false,
                traffic_light_position: None,
            }),
            show: !super::chrome::hidden(),
            focus: !super::chrome::hidden(),
            ..Default::default()
        };
        gpui_kit::open_window(options, cx, move |window, cx| {
            let handle = window.window_handle();
            controller.update(cx, |ctrl, _| {
                ctrl.terminal_windows.insert(map_host_id.clone(), handle);
            });
            let view = cx.new(|cx| {
                crate::ui::terminal::TerminalWorkspaceView::new(
                    host,
                    client_id,
                    client_name,
                    transport,
                    mcp,
                    window,
                    cx,
                )
            });
            #[cfg(target_os = "macos")]
            super::dock::register_terminal(&controller, &view, window, cx);
            view
        })
        .detach_and_log_err(cx);
    }

    pub fn start_nearby_pairing(&mut self, address: String, pin: String) {
        if self.pairing_in_progress {
            return;
        }
        self.pair_generation = self.pair_generation.wrapping_add(1);
        self.pairing_in_progress = true;
        self.pairing_status = None;
        self.code_failure = None;
        self.pending_pair_target = Some(PendingPair::new(address.clone()));
        self.host_client.pair_nearby(
            address,
            pin,
            self.store_data.client_name.clone(),
            self.pair_generation,
        );
    }

    /// The Host cannot confirm which folder or window lies under the pointer, so files
    /// dropped on the remote desktop wait in the transfer window for a chosen folder.
    pub fn drop_files_on_desktop(&mut self, paths: Vec<std::path::PathBuf>, cx: &mut Context<Self>) {
        let Some(id) = self.paired_session_host().map(|h| h.host_id.clone()) else {
            self.push_session_toast(NoticeLevel::Warning, tr::ft_drop_no_host());
            cx.notify();
            return;
        };
        self.open_file_transfer(Some(id), paths, cx);
    }

    pub fn open_file_transfer_window(&mut self, host_id: Option<String>, cx: &mut Context<Self>) {
        self.open_file_transfer(host_id, Vec::new(), cx);
    }

    pub fn refresh_remote_apps(&mut self, host_id: Option<String>, cx: &mut Context<Self>) {
        self.refresh_remote_apps_with_options(host_id, false, cx);
    }

    pub fn refresh_remote_apps_force(&mut self, host_id: Option<String>, cx: &mut Context<Self>) {
        self.refresh_remote_apps_with_options(host_id, true, cx);
    }

    fn refresh_remote_apps_with_options(
        &mut self,
        host_id: Option<String>,
        clear_snapshots: bool,
        cx: &mut Context<Self>,
    ) {
        let host_id = host_id.or_else(|| self.selected_host_id.clone());
        let Some(host) = host_id
            .as_deref()
            .and_then(|id| self.store_data.hosts.iter().find(|h| h.host_id == id))
            .cloned()
        else {
            return;
        };
        if clear_snapshots {
            self.remote_app_manager.clear_host_snapshots(&host.host_id);
        }
        let client_id = self.store_data.client_id.clone();
        // Reserve before spawning. A later pairing can replace this request
        // even if its network task starts first.
        let request = self.remote_app_manager.begin_catalog(&host, &client_id);
        if !host.host_id.starts_with(deskpane_iroh::PREFIX) {
            self.remote_app_manager.finish_catalog(&request, &Err(
                crate::remote_app::RemoteAppError::UnsupportedHost(tr::network_video_required().into()),
            ));
            cx.notify();
            return;
        }
        let client_name = self.store_data.client_name.clone();
        let transport = self.host_client.transport();
        cx.spawn(async move |weak, cx| {
            let result = crate::transport::client::shared_runtime()
                .spawn(crate::remote_app::fetch_remote_app_inventory(host.clone(), client_id, client_name, transport))
                .await
                .unwrap_or_else(|e| Err(crate::remote_app::RemoteAppError::Transport(e.to_string())));
            let _ = weak.update(cx, |ctrl, cx| {
                if ctrl.remote_app_manager.finish_catalog(&request, &result) {
                    if let Ok(inv) = &result {
                        ctrl.remote_app_manager
                            .favorites()
                            .sync_catalog_names(&inv.host_id, &inv.apps);
                        ctrl.remote_app_manager
                            .prune_closed_window_snapshots(&inv.host_id, &inv.windows);
                        ctrl.remote_app_manager
                            .clear_favorite_launches_for_running(&inv.host_id, &inv.windows);
                        if inv.supports_app_snapshots && ctrl.keeps_last_picture() {
                            ctrl.fetch_remote_app_snapshots_for(&host, &inv.windows, cx);
                        }
                    }
                    cx.notify();
                }
            });
        })
        .detach();
        cx.notify();
    }

    fn fetch_remote_app_snapshots_for(
        &mut self,
        host: &PairedHostRecord,
        windows: &[deskpane_protocol::RemoteWindowInfo],
        cx: &mut Context<Self>,
    ) {
        let Some((generation, window_ids)) = self
            .remote_app_manager
            .begin_snapshot_fetch(&host.host_id, windows)
        else {
            return;
        };
        let record = host.clone();
        let host_id = host.host_id.clone();
        let client_id = self.store_data.client_id.clone();
        let client_name = self.store_data.client_name.clone();
        let transport = self.host_client.transport();
        let requested_ids = window_ids.clone();
        cx.spawn(async move |weak, cx| {
            let fetched = crate::transport::client::shared_runtime()
                .spawn(crate::remote_app::fetch_remote_app_snapshots(
                    record,
                    client_id,
                    client_name,
                    window_ids,
                    transport,
                ))
                .await
                .unwrap_or_else(|e| Err(crate::remote_app::RemoteAppError::Transport(e.to_string())));
            let rendered: std::collections::HashMap<String, Option<Arc<gpui_kit::RenderImage>>> =
                match fetched {
                    Ok(map) => map
                        .into_iter()
                        .map(|(wid, img)| {
                            let decoded = img.as_ref().and_then(crate::model::last_picture::render_image);
                            (wid, decoded)
                        })
                        .collect(),
                    Err(_) => std::collections::HashMap::new(),
                };
            let _ = weak.update(cx, |ctrl, cx| {
                if ctrl
                    .remote_app_manager
                    .finish_snapshot_fetch(&host_id, generation, &requested_ids, rendered)
                {
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub fn toggle_remote_app_favorite(
        &mut self,
        host_id: String,
        app_id: String,
        cx: &mut Context<Self>,
    ) {
        self.toggle_remote_app_favorite_named(host_id, app_id, String::new(), cx);
    }

    pub fn toggle_remote_app_favorite_named(
        &mut self,
        host_id: String,
        app_id: String,
        name: String,
        cx: &mut Context<Self>,
    ) {
        self.remote_app_manager
            .favorites()
            .toggle_favorite_named(&host_id, &app_id, &name);
        cx.notify();
    }

    /// Launches a stopped favorite app directly from its preview tile:
    /// shows in-tile launching state, opens the remote window only once `Ready`,
    /// or surfaces a retryable in-tile error without popping up an empty window.
    pub fn launch_favorite_remote_app(
        &mut self,
        host_id: String,
        app_id: String,
        click_count: usize,
        cx: &mut Context<Self>,
    ) {
        let Some(host) = self
            .store_data
            .hosts
            .iter()
            .find(|h| h.host_id == host_id)
            .cloned()
        else {
            return;
        };
        if !self
            .remote_app_manager
            .begin_favorite_launch(&host.host_id, &app_id, click_count)
        {
            return;
        }
        cx.notify();

        let client_id = self.store_data.client_id.clone();
        let client_name = self.store_data.client_name.clone();
        let transport = self.host_client.transport();
        match self.remote_app_manager.launch_remote_app(
            host.clone(),
            client_id,
            client_name,
            app_id.clone(),
            transport,
        ) {
            Ok((session, events)) => {
                let host_id_done = host.host_id.clone();
                let host_name = host.host_name.clone();
                let app_id_done = app_id.clone();
                cx.spawn(async move |weak, cx| {
                    let mut ready_summary = None;
                    let mut failure_reason = None;
                    while let Ok(ev) = events.recv().await {
                        match ev {
                            crate::remote_app::RemoteAppSessionEvent::Connecting => {}
                            crate::remote_app::RemoteAppSessionEvent::Ready(summary) => {
                                ready_summary = Some(summary);
                                break;
                            }
                            crate::remote_app::RemoteAppSessionEvent::Disconnected {
                                reason,
                                ..
                            } => {
                                failure_reason = Some(reason);
                                break;
                            }
                            _ => {}
                        }
                    }
                    let _ = weak.update(cx, |ctrl, cx| {
                        if let Some(summary) = ready_summary {
                            ctrl.remote_app_manager.finish_favorite_launch(
                                &host_id_done,
                                &app_id_done,
                                None,
                            );
                            events.push_front(crate::remote_app::RemoteAppSessionEvent::Ready(
                                summary,
                            ));
                            ctrl.open_remote_app_window(session, events, &host_name, cx);
                            ctrl.refresh_remote_apps(Some(host_id_done), cx);
                        } else {
                            session.disconnect();
                            let reason = failure_reason
                                .unwrap_or_else(|| tr::app_launch_timeout().into());
                            ctrl.remote_app_manager.finish_favorite_launch(
                                &host_id_done,
                                &app_id_done,
                                Some(reason.clone()),
                            );
                            ctrl.push_notice(NoticeLevel::Warning, reason);
                        }
                        cx.notify();
                    });
                })
                .detach();
            }
            Err(err) => {
                let reason = err.to_string();
                self.remote_app_manager.finish_favorite_launch(
                    &host.host_id,
                    &app_id,
                    Some(reason.clone()),
                );
                self.push_notice(NoticeLevel::Warning, reason);
                cx.notify();
            }
        }
    }

    pub fn focus_remote_app_window(&mut self, session_id: &str, cx: &mut Context<Self>) -> bool {
        if let Some(handle) = self.remote_app_windows.get(session_id).copied() {
            let alive = handle
                .update(cx, |_, window, _| super::chrome::activate(window))
                .is_ok();
            if alive {
                return true;
            }
            remove_remote_app_window_tracking(self, session_id);
        }
        false
    }

    pub fn launch_remote_app_window(
        &mut self,
        host_id: Option<String>,
        app_id: String,
        cx: &mut Context<Self>,
    ) {
        let host_id = host_id.or_else(|| self.selected_host_id.clone());
        let Some(host) = host_id
            .as_deref()
            .and_then(|id| self.store_data.hosts.iter().find(|h| h.host_id == id))
            .cloned()
        else {
            return;
        };
        let client_id = self.store_data.client_id.clone();
        let client_name = self.store_data.client_name.clone();
        let transport = self.host_client.transport();
        match self
            .remote_app_manager
            .launch_remote_app(host.clone(), client_id, client_name, app_id, transport)
        {
            Ok((session, events)) => {
                self.open_remote_app_window(session, events, &host.host_name, cx);
            }
            Err(err) => {
                self.push_notice(NoticeLevel::Warning, err.to_string());
                cx.notify();
            }
        }
    }

    pub fn attach_remote_window(
        &mut self,
        host_id: Option<String>,
        window_id: String,
        cx: &mut Context<Self>,
    ) {
        let host_id = host_id.or_else(|| self.selected_host_id.clone());
        let Some(host) = host_id
            .as_deref()
            .and_then(|id| self.store_data.hosts.iter().find(|h| h.host_id == id))
            .cloned()
        else {
            return;
        };
        if let Some(existing) = self
            .remote_app_manager
            .find_session_for_window(&host.host_id, &window_id)
        {
            self.focus_remote_app_window(existing.session_id(), cx);
            return;
        }
        let client_id = self.store_data.client_id.clone();
        let client_name = self.store_data.client_name.clone();
        let transport = self.host_client.transport();
        match self
            .remote_app_manager
            .attach_remote_window(host.clone(), client_id, client_name, window_id, transport)
        {
            Ok((session, events)) => {
                self.open_remote_app_window(session, events, &host.host_name, cx);
            }
            Err(err) => {
                self.push_notice(NoticeLevel::Warning, err.to_string());
                cx.notify();
            }
        }
    }

    fn open_remote_app_window(
        &mut self,
        session: Arc<crate::remote_app::RemoteAppSessionHandle>,
        events: crate::remote_app::RemoteAppEvents,
        host_name: &str,
        cx: &mut Context<Self>,
    ) {
        let session_id = session.session_id().to_string();
        let summary = session.summary();
        let title = tr::remote_app_window_title(
            crate::remote_app::remote_app_display_title(&summary.window),
            host_name,
        );
        let controller = cx.entity().clone();
        let bounds = Bounds::centered(None, size(px(1020.0), px(700.0)), cx);
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            window_min_size: Some(size(px(480.0), px(320.0))),
            titlebar: Some(TitlebarOptions {
                title: Some(title.into()),
                appears_transparent: false,
                traffic_light_position: None,
            }),
            show: !super::chrome::hidden(),
            focus: !super::chrome::hidden(),
            ..Default::default()
        };
        let pending = session.clone();
        let opening = gpui_kit::open_window(options, cx, move |window, cx| {
            let handle = window.window_handle();
            let host_id = session.summary().host_id;
            controller.update(cx, |ctrl, _| {
                ctrl.remote_app_window_hosts.insert(session_id.clone(), host_id);
                ctrl.remote_app_windows.insert(session_id.clone(), handle);
            });
            cx.new(|cx| {
                super::remote_app_window::RemoteAppWindowView::new(
                    controller,
                    session,
                    events,
                    window,
                    cx,
                )
            })
        });
        cx.spawn(async move |weak, cx| {
            if let Err(error) = opening.await {
                pending.disconnect();
                let _ = weak.update(cx, |controller, cx| {
                    controller.push_notice(NoticeLevel::Warning, error.to_string());
                    cx.notify();
                });
            }
        }).detach();
    }

    fn open_file_transfer(
        &mut self,
        host_id: Option<String>,
        dropped: Vec<std::path::PathBuf>,
        cx: &mut Context<Self>,
    ) {
        let host_id = host_id.or_else(|| self.selected_host_id.clone());
        let Some(host) = host_id
            .as_deref()
            .and_then(|id| self.store_data.hosts.iter().find(|host| host.host_id == id))
            .cloned()
        else {
            self.push_notice(
                NoticeLevel::Info,
                tr::pair_before_file_transfer().to_string(),
            );
            cx.notify();
            return;
        };

        if let Some(handle) = self.file_transfer_windows.get(&host.host_id).copied() {
            let alive = handle
                .update(cx, |_, window, _| super::chrome::activate(window))
                .is_ok();
            if alive {
                if let Some(view) = self.file_transfer_views.get(&host.host_id) {
                    let _ = view.update(cx, |view, cx| view.offer_dropped(dropped, cx));
                }
                return;
            }
            self.file_transfer_windows.remove(&host.host_id);
        }

        let client_id = self.store_data.client_id.clone();
        let client_name = self.store_data.client_name.clone();
        let transport = self.host_client.transport();
        let video_pressure = self.video_pressure.clone();
        let controller = cx.entity().clone();
        let map_host_id = host.host_id.clone();
        let bounds = Bounds::centered(None, size(px(1080.0), px(680.0)), cx);
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            window_min_size: Some(size(px(760.0), px(480.0))),
            titlebar: Some(TitlebarOptions {
                title: Some(tr::file_transfer_window_title(&host.host_name).into()),
                appears_transparent: false,
                traffic_light_position: None,
            }),
            show: !super::chrome::hidden(),
            focus: !super::chrome::hidden(),
            ..Default::default()
        };
        gpui_kit::open_window(options, cx, move |window, cx| {
            let handle = window.window_handle();
            let ctrl_for_view = controller.clone();
            controller.update(cx, |ctrl, _| {
                ctrl.file_transfer_windows
                    .insert(map_host_id.clone(), handle);
            });
            let view = cx.new(|cx| {
                let mut view = crate::ui::file_transfer::FileTransferWorkspaceView::new(
                    host,
                    client_id,
                    client_name,
                    transport,
                    video_pressure,
                    ctrl_for_view,
                    window,
                    cx,
                );
                view.offer_dropped(dropped, cx);
                view
            });
            controller.update(cx, |ctrl, _| {
                ctrl.file_transfer_views.insert(map_host_id, view.downgrade());
            });
            view
        })
        .detach_and_log_err(cx);
    }

    /// Pulls the current authorized remote file clipboard offer into a local staging folder
    /// over a dedicated file transfer connection and places the local files onto the OS clipboard.
    pub fn fetch_remote_clipboard_files(&mut self, cx: &mut Context<Self>) {
        // The ownership check can wait, then poll away an unknown baseline.
        #[cfg(windows)]
        let clicked = (self.access.lease.generation(), self.local_clipboard.download_count());
        let Some(held) = self.hold_clipboard() else {
            self.push_session_toast(NoticeLevel::Warning, tr::ft_clipboard_failed().to_string());
            return;
        };
        let fetch = self.clipboard_owner.claim().and_then(|claim| {
            self.file_clipboard_controller.fetch_for_clipboard(
                &self.access.lease, claim, &mut *self.local_clipboard,
                #[cfg(windows)]
                clicked,
            )
        });
        drop(held);
        let Some(fetch) = fetch else {
            return;
        };
        let Some(host) = self.paired_session_host().cloned() else {
            return;
        };
        let client_id = self.store_data.client_id.clone();
        let client_name = self.store_data.client_name.clone();
        let transport = self.host_client.transport();
        let video_pressure = self.video_pressure.clone();
        let root = deskpane_host::file_transfer::path_safety::default_transfer_dir();
        let Ok(dest_dir) = deskpane_host::file_transfer::path_safety::ensure_safe_dir_entry(
            &root, "DeskPane Clipboard",
        ) else {
            self.push_session_toast(NoticeLevel::Warning, tr::ft_clipboard_failed().to_string());
            return;
        };
        let Ok(dest_dir) = deskpane_host::file_transfer::path_safety::ensure_safe_dir_entry(
            &dest_dir, &uuid::Uuid::new_v4().to_string(),
        ) else {
            self.push_session_toast(NoticeLevel::Warning, tr::ft_clipboard_failed().to_string());
            return;
        };

        cx.spawn(async move |this, cx| {
            let (conn, rx) = crate::transport::FileTransferConnection::new(
                host,
                client_id,
                client_name,
                transport,
                video_pressure,
            );
            conn.connect_clipboard(fetch.basis.clone());
            let transfer_id = uuid::Uuid::new_v4().to_string();
            let mut started = false;
            while let Ok(ev) = rx.recv().await {
                match ev.event {
                    crate::transport::FileTransferClientEvent::Ready(_) if !started => {
                        started = true;
                        conn.send(crate::transport::FileTransferCommand::FetchClipboard {
                            transfer_id: transfer_id.clone(),
                            update_id: fetch.offer.update_id.clone(),
                            local_dest_dir: dest_dir.clone(),
                            conflict_policy: deskpane_protocol::ConflictPolicy::KeepBoth,
                        });
                    }
                    crate::transport::FileTransferClientEvent::TransferCompleted {
                        transfer_id: id,
                        success,
                        saved_paths,
                        error_message,
                        ..
                    } if id == transfer_id => {
                        let _ = this.update(cx, |ctrl, cx| {
                            if success && !saved_paths.is_empty() {
                                if ctrl.place_fetched_files(&fetch, &saved_paths) {
                                    let ready = tr::ft_clipboard_ready().to_string();
                                    ctrl.push_session_toast(NoticeLevel::Success, ready);
                                } else {
                                    let failed = tr::ft_clipboard_failed().to_string();
                                    ctrl.push_session_toast(NoticeLevel::Warning, failed);
                                }
                            } else if !fetch.basis.holds() {
                                return;
                            } else if let Some(err) = error_message {
                                ctrl.push_session_toast(NoticeLevel::Warning, err);
                            }
                            cx.notify();
                        });
                        break;
                    }
                    crate::transport::FileTransferClientEvent::Disconnected { reason, .. } => {
                        let _ = this.update(cx, |ctrl, cx| {
                            ctrl.push_session_toast(NoticeLevel::Warning, reason);
                            cx.notify();
                        });
                        break;
                    }
                    _ => {}
                }
            }
            conn.close();
        })
        .detach();
    }

    fn place_fetched_files(&mut self, fetch: &Fetch, paths: &[std::path::PathBuf]) -> bool {
        let Some(held) = self.hold_clipboard() else { return false };
        let (lease, local) = (&self.access.lease, &mut *self.local_clipboard);
        let written = self.file_clipboard_controller.finish_fetch(fetch, paths, lease, local, &held);
        if written {
            self.clipboard_controller.host_files_written(self.file_clipboard_controller.observed_count());
        }
        written
    }

    /// Uploads local files currently copied on the client clipboard to the Host's default
    /// transfer directory over a dedicated file transfer connection without auto-overwriting.
    pub fn send_local_clipboard_files(&mut self, cx: &mut Context<Self>) {
        // The button shows an offer that may have ended since.
        let upload = self.hold_clipboard().and_then(|_held| {
            let count = self.local_clipboard.change_count();
            let claim = self.clipboard_owner.claim()?;
            self.file_clipboard_controller.begin_upload(&self.access.lease, claim, count)
        });
        let Some(Upload { sources, basis }) = upload else {
            self.push_session_toast(NoticeLevel::Warning, tr::ft_clipboard_ended().to_string());
            return;
        };
        let Some(host) = self.paired_session_host().cloned() else {
            return;
        };
        let client_id = self.store_data.client_id.clone();
        let client_name = self.store_data.client_name.clone();
        let transport = self.host_client.transport();
        let video_pressure = self.video_pressure.clone();

        cx.spawn(async move |this, cx| {
            let (conn, rx) = crate::transport::FileTransferConnection::new(
                host,
                client_id,
                client_name,
                transport,
                video_pressure,
            );
            conn.connect_clipboard(basis.clone());
            let transfer_id = uuid::Uuid::new_v4().to_string();
            let mut started = false;
            while let Ok(ev) = rx.recv().await {
                match ev.event {
                    crate::transport::FileTransferClientEvent::Ready(welcome) if !started => {
                        started = true;
                        conn.send(crate::transport::FileTransferCommand::Upload {
                            transfer_id: transfer_id.clone(),
                            local_sources: sources.clone(),
                            remote_dest_dir: welcome.default_dir,
                            conflict_policy: deskpane_protocol::ConflictPolicy::KeepBoth,
                            resume_token: Some(transfer_id.clone()),
                        });
                    }
                    crate::transport::FileTransferClientEvent::TransferCompleted {
                        transfer_id: id,
                        success,
                        error_message,
                        ..
                    } if id == transfer_id => {
                        let _ = this.update(cx, |ctrl, cx| {
                            if !basis.holds() {
                                return;
                            }
                            if success {
                                ctrl.file_clipboard_controller.end_local_offer();
                                ctrl.push_session_toast(
                                    NoticeLevel::Success,
                                    tr::ft_status_verifying().to_string(),
                                );
                            } else if let Some(err) = error_message {
                                ctrl.push_session_toast(NoticeLevel::Warning, err);
                            }
                            cx.notify();
                        });
                        break;
                    }
                    crate::transport::FileTransferClientEvent::Disconnected { reason, .. } => {
                        let _ = this.update(cx, |ctrl, cx| {
                            ctrl.push_session_toast(NoticeLevel::Warning, reason);
                            cx.notify();
                        });
                        break;
                    }
                    _ => {}
                }
            }
            conn.close();
        })
        .detach();
    }

    fn host_removed(&mut self, host_id: &str, cx: &mut Context<Self>) {
        let updated = self.pairings.shown();
        let selected = self.selected_host_id.as_deref() == Some(host_id);
        if selected {
            self.selected_host_id = updated.hosts.first().map(|h| h.host_id.clone());
        }
        match desktop_after_unpair(host_id, selected, self.is_session_open(), self.session_host_id()) {
            DesktopAfterUnpair::Exit => {
                let handle = self.session_window;
                self.exit_desktop_session("unpair", cx);
                if let Some(handle) = handle {
                    let _ = handle.update(cx, |_, window, _| window.remove_window());
                }
            }
            DesktopAfterUnpair::RefreshStandby => {
                self.sync_selected_host_standby_prefs();
                self.reconcile_standby_preview_for_selected_host();
            }
            DesktopAfterUnpair::Keep => {}
        }
        self.store_data = updated;
        self.mcp.sync_paired_hosts(&self.store_data);
        close_host_windows(
            host_id,
            [&mut self.terminal_windows, &mut self.file_transfer_windows],
            cx,
        );
        self.file_transfer_views.remove(host_id);
        for session in self.remote_app_manager.list_remote_app_sessions() {
            if session.host_id == host_id {
                close_host_windows(&session.session_id, [&mut self.remote_app_windows], cx);
                self.remote_app_window_hosts.remove(&session.session_id);
            }
        }
        // Retained (disconnected) views are no longer in the manager, so
        // close them via the host tracking map; other hosts stay open.
        for session_id in retained_window_session_ids(host_id, &self.remote_app_window_hosts) {
            close_host_windows(&session_id, [&mut self.remote_app_windows], cx);
            self.remote_app_window_hosts.remove(&session_id);
        }
        self.remote_app_manager.disconnect_host_sessions(host_id);
        self.remote_app_manager.favorites().remove_host(host_id);
        self.host_offline(host_id);
        self.cached_displays_by_host.remove(host_id);
        if self
            .last_connect_error
            .as_ref()
            .is_some_and(|(id, _)| id == host_id)
        {
            self.last_connect_error = None;
        }
        let _ = self.prepare_preferences();
        self.prefs.forget_host(host_id);
        self.prefs_store.forgotten(host_id);
        // A Host that was paired again by now starts with new ones.
        self.prefs.initialize_profiles(&self.store_data.hosts, Default::default());
        self.save_preferences();
        self.push_notice(NoticeLevel::Info, tr::unpaired_device().to_string());
    }

    pub fn audio_quality(&self) -> NetworkAudioQuality {
        self.profile(Surface::Session).audio_quality
    }

    pub fn set_audio_quality(&mut self, quality: NetworkAudioQuality, cx: &mut Context<Self>) {
        self.edit_profile(Surface::Session, |p| p.audio_quality = quality);
        self.refresh_audio_format();
        cx.notify();
    }

    fn refresh_audio_format(&mut self) {
        let target = self.audio_quality().format(self.local_pcm, self.remote_pcm);
        if self.video_router.network_audio_active && self.requested_audio != Some(target) {
            self.start_network_audio_stream();
        }
    }

    fn start_network_audio_stream(&mut self) {
        if !self.lifecycle.host_link.is_connected()
            || self.stream.visibility.suspended()
            || !start_audio_allowed(self.host_supports_audio_stream, self.profile(Surface::Session).audio.muted, self.stream.visibility.suspended())
        {
            return;
        }
        let mut req = StartAudioStream::default_low_latency();
        (req.codec, req.bitrate_bps) = self.audio_quality().format(self.local_pcm, self.remote_pcm);
        req.stream_id = self.audio_stream_id.wrapping_add(1).max(1);
        if let Err(rc) = self.bridge.start_network_audio(
            req.codec == AudioCodec::PcmS16le,
            req.stream_id,
            AUDIO_SAMPLE_RATE_HZ,
            AUDIO_CHANNELS,
            AUDIO_FRAME_DURATION_MS,
        ) {
            tracing::warn!(rc, "failed to start network audio player");
            return;
        }
        self.requested_audio = Some((req.codec, req.bitrate_bps));
        self.audio_stream_id = req.stream_id;
        self.actual_audio = None;
        self.last_applied_audio_extra_ms = 0.0;
        self.apply_audio_extra_buffer_if_needed();
        self.video_router.network_audio_active = true;
        self.network_audio_status_note = None;
        self.audio_snapshot = self.bridge.audio_snapshot();
        self.host_client
            .send(WireMessage::v1(MessageBody::StartAudioStream(req)));
    }

    fn stop_network_video_stream(&mut self, reason: &str) {
        let (was_video, was_audio) = self.video_router.on_host_disconnected();
        self.teardown_network_media_streams(was_video, was_audio, reason);
        if self.video_router.preference == VideoSourcePreference::NetworkIroh {
            self.current_frame = None;
            self.video_signal = Self::armed_network_video_signal();
        }
    }

    fn teardown_network_media_streams(
        &mut self,
        had_video: bool,
        had_audio: bool,
        _reason: &str,
    ) {
        if had_audio {
            self.actual_audio = None;
            self.requested_audio = None;
            self.network_audio_status_note = None;
            self.last_applied_audio_extra_ms = 0.0;
            self.bridge.set_network_audio_extra_buffer_ms(0.0);
            if self.lifecycle.host_link.is_connected() {
                self.host_client
                    .send(WireMessage::v1(MessageBody::StopAudioStream(
                        StopAudioStream {
                            stream_id: self.audio_stream_id,
                        },
                    )));
            }
            self.bridge.stop_network_audio();
        }
        if had_video {
            self.reset_stream_cursor();
            self.stream.waiting_for_display = false;
            self.stream.pending_audio = false;
            self.app_scene = None;
            self.pause_video(None);
            self.av_sync.lock().set_video_active(false);
            self.network_video_codec = None;
            self.network_video_encoder = None;
            self.network_video_chroma = None;
            self.network_video_chroma_reason = None;
            self.network_video_encoder_diagnostics = None;
            self.network_video_bitrate_mbps = 0.0;
            self.network_video_status_note = None;
            if self.lifecycle.host_link.is_connected() {
                self.host_client
                    .send(WireMessage::v1(MessageBody::StopStream(StopStream {
                        stream_id: 0,
                    })));
            }
            self.bridge.close_network_video(0);
        }
        if had_audio || had_video {
            self.audio_snapshot = self.bridge.audio_snapshot();
        }
    }

    fn start_active_network_video_stream(&mut self, start_audio: bool) {
        // Safety gate: always release all held remote keys/buttons before switching video sources!
        let release_msgs = self.input_controller.release_all("video_source_switch");
        self.host_client.send_batch(release_msgs);

        let host_label = self
            .session_host()
            .map(|h| tr::network_video_from(&h.host_name))
            .unwrap_or_else(|| tr::network_video().to_string());
        self.current_frame = None;
        self.render_fps = 0.0;
        self.render_fps_frames = 0;
        self.render_fps_start = Instant::now();
        self.network_video_bitrate_mbps = 0.0;
        self.network_video_codec = Some(VideoCodec::Hevc);
        self.network_video_chroma = None;
        self.network_video_chroma_reason = None;
        self.network_video_encoder_diagnostics = None;
        self.network_video_status_note = None;
        self.video_router.network_video_active = true;
        self.pause_video(None);
        let (submitted, decoded, dropped) = {
            let primary = self.shared_video.primary_slot();
            let slot = primary.lock();
            (slot.submitted_frames, slot.received_frames, slot.dropped_frames)
        };
        self.received_frames = decoded;
        self.dropped_frames = dropped;
        self.stream.start(submitted, decoded, dropped, self.awaiting_desktop);
        self.stream.pending_audio = start_audio && self.host_supports_audio_stream;
        self.mode_classifier.reset_session();
        let initial_mode = self
            .mode_classifier
            .set_relative_mouse_mode(self.relative_mouse_mode, Instant::now());
        {
            let now = Instant::now();
            let mut sync = self.av_sync.lock();
            sync.on_connected(now);
            sync.set_effective_mode(initial_mode, now);
            sync.set_video_active(true);
            sync.set_window_hidden(self.stream.visibility.suspended());
            self.sync_snapshot = sync.snapshot(now, NativeBridge::mach_now_ns());
        }
        self.last_applied_audio_extra_ms = 0.0;
        self.bridge.set_network_audio_extra_buffer_ms(0.0);
        self.video_router.active_video_device_id = Some(NETWORK_VIDEO_DEVICE_ID.to_string());

        let setup = Instant::now();
        let _ = self
            .bridge
            .open_network_video(0, VideoCodec::Hevc, Some(&host_label));
        self.stream.setup_ms = Some(setup.elapsed().as_millis() as u64);
        self.request_network_video();
        if !start_audio {
            self.audio_snapshot = self.bridge.audio_snapshot();
        }
        self.sync_native_control_hooks();
    }

    /// The Host lists no display, so there is no picture to ask for until it
    /// adds one or a monitor comes back.
    pub fn host_without_display(&self) -> bool {
        self.host_virtual_display && self.remote_displays.is_empty()
    }

    fn request_network_video(&mut self) {
        if self.stream.waiting_for_display || self.stream.visibility.suspended() {
            return;
        }
        if !self.host_without_display() {
            self.enqueue_video_request();
        }
        // Starting the output device can block. Queue StartStream first,
        // including on the first display report and on visibility resume.
        if std::mem::take(&mut self.stream.pending_audio) {
            let setup = Instant::now();
            self.start_network_audio_stream();
            self.stream.setup_ms = Some(self.stream.setup_ms.unwrap_or(0) + setup.elapsed().as_millis() as u64);
        }
    }

    fn enqueue_video_request(&mut self) {
        let Some(max_fps) = self.stream.prepare_start_fps(self.display_hz, self.frame_rate(), self.host_limits) else {
            return;
        };
        self.send_scene_lock();
        let display_id = self
            .selected_display_id
            .clone()
            .or_else(|| self.remote_displays.first().map(|d| d.id.clone()))
            .unwrap_or_else(|| "DISPLAY1".to_string());
        // Non-game controlling streams default to a client-rendered cursor
        // when the Host can suppress its own cursor in the frame; game
        // mode, viewers, and older Hosts keep the Host-rendered cursor.
        let cursor_mode = self.desired_cursor_mode();
        let request = StartStream {
            stream_id: 0,
            target: CaptureTarget::Display { display_id },
            codec_prefs: self.bridge.supported_codecs(),
            max_width: 3840,
            max_height: 2160,
            scale_factor: 2.0,
            max_fps,
            policy: self.host_video_policy.then(|| self.video_policy()),
            cursor_mode,
        };
        if self.host_client.try_send(WireMessage::v1(MessageBody::StartStream(request))) {
            self.stream_cursor_mode = Some(cursor_mode);
            if !self.host_local_synced_cursor {
                self.cursor_state.mode = CursorMode::RemoteOnly;
            }
            self.sync_native_control_hooks();
        }
    }

    fn desired_cursor_mode(&self) -> StreamCursorMode {
        crate::model::state::desired_stream_cursor_mode(
            self.mode_classifier.effective_mode() == EffectiveSyncMode::Game,
            self.relative_mouse_mode,
            self.lifecycle.desired_control_state,
            self.host_control_enabled,
            self.host_local_synced_cursor,
        )
    }

    fn reset_stream_cursor(&mut self) {
        self.stream_cursor_mode = None;
        self.cursor_state.mode = CursorMode::RemoteOnly;
        self.sync_native_control_hooks();
    }

    // Cursor changes must not pause video, release held input or restart scene detection.
    fn reconcile_cursor_mode(&mut self) {
        if !self.network_video_active() {
            self.reset_stream_cursor();
            return;
        }
        let cursor_mode = self.desired_cursor_mode();
        if self.host_local_synced_cursor
            && self.stream_cursor_mode.is_some_and(|sent| sent != cursor_mode)
            && self.host_link().is_connected()
            && self.host_client.try_send(WireMessage::v1(MessageBody::SetCursorMode {
                stream_id: 0, cursor_mode,
            }))
        {
            self.stream_cursor_mode = Some(cursor_mode);
        }
        self.sync_native_control_hooks();
    }

    fn select_network_video(&mut self) {
        let availability = self.network_video_availability();
        let session_open = self.is_session_open();
        let host_connecting = self.lifecycle.host_link.is_connecting();
        let action = self.video_router.select_network_video(
            &availability,
            session_open,
            host_connecting,
            self.host_supports_audio_stream,
        );
        match action {
            NetworkSelectAction::Rejected { reason } => {
                self.push_notice(NoticeLevel::Warning, reason.clone());
                self.push_session_toast(NoticeLevel::Warning, reason);
            }
            NetworkSelectAction::StartStreamNow { start_audio } => {
                self.start_active_network_video_stream(start_audio);
            }
            NetworkSelectAction::ArmStandby { connect_host } => {
                let release_msgs = self.input_controller.release_all("video_source_switch");
                self.host_client.send_batch(release_msgs);
                self.network_video_bitrate_mbps = 0.;
                self.network_video_status_note = None;
                self.activate_preview();

                if connect_host {
                    let selected_id = self.session_host_id().map(str::to_owned);
                    if let Some(SessionCommand::ConnectHost(host_id)) =
                        self.lifecycle.connect_in_open_session(selected_id.as_deref())
                    {
                        self.connect_host_by_id(&host_id);
                    }
                } else {
                    self.push_notice(
                        NoticeLevel::Info,
                        tr::network_video_chosen().to_string(),
                    );
                }
                self.sync_native_control_hooks();
            }
        }
    }

    fn select_video_device(&mut self, device_id: &str) {
        // Safety gate: always release all held remote keys/buttons before switching video sources!
        let release_msgs = self.input_controller.release_all("video_source_switch");
        self.host_client.send_batch(release_msgs);

        let had_video = self.video_router.network_video_active;
        let had_audio = self.video_router.network_audio_active;
        let LocalSelectAction::ActivateLocal {
            stop_network_stream, ..
        } = self.video_router.select_local_device(device_id);
        if stop_network_stream {
            // A new source cannot inherit the hidden network picture. Revoke
            // before teardown reports the pause, even if capture never starts.
            self.input_controller.picture_failed();
            self.teardown_network_media_streams(had_video, had_audio, "switch_to_local_device");
        }
        self.reconcile_cursor_mode();
        self.activate_preview();
    }

    /// Streams a display the Host chose for this visit, without saving it
    /// as the preferred display: its ID only lives as long as the display.
    fn follow_remote_display(&mut self, display_id: String) {
        self.selected_display_id = Some(display_id.clone());
        self.host_client
            .send(WireMessage::v1(MessageBody::SelectDisplay(SelectDisplay { display_id })));
        if self.video_router.network_video_active {
            let start_audio = self.host_supports_audio_stream && !self.video_router.network_audio_active;
            self.start_active_network_video_stream(start_audio);
        }
    }

    /// Asks the Host for its dedicated display in `mode`, or to remove it.
    pub fn request_virtual_display(&mut self, mode: Option<deskpane_protocol::DisplayMode>) {
        let layout = self.virtual_display_layout();
        self.request_virtual_display_in(mode, layout);
    }

    /// Asks the Host for its dedicated display in `mode` and `layout`.
    pub fn request_virtual_display_in(
        &mut self,
        mode: Option<deskpane_protocol::DisplayMode>,
        layout: deskpane_protocol::VirtualDisplayLayout,
    ) {
        if self.host_virtual_display && self.can_manage_virtual_display() {
            if mode.is_none() {
                self.pending_follow_virtual_id = None;
            }
            self.vd_auto_apply.manual_request(mode, layout);
            self.maybe_auto_apply_virtual_display();
        }
    }

    /// Whether the visitor may add, change or remove the virtual display:
    /// while they are in control and the Host grants it. Input that only
    /// pauses, because the displays change or the picture restarts, does not
    /// count: the virtual display itself may be why.
    pub fn can_manage_virtual_display(&self) -> bool {
        self.lifecycle.desired_control_state == ControlState::Controlling
            && self.lifecycle.host_link.is_connected()
            && self.host_control_enabled
    }

    /// Saved virtual display preference for `host_id` (shared by Settings and Control Center).
    pub fn virtual_display_pref(
        &self,
        host_id: &str,
    ) -> crate::model::store::VirtualDisplayPreference {
        self.prefs.virtual_display_pref(host_id)
    }

    fn save_virtual_display_pref(
        &mut self,
        host_id: &str,
        pref: crate::model::store::VirtualDisplayPreference,
    ) {
        self.prefs.virtual_displays.insert(host_id.to_owned(), pref);
        if pref.layout == deskpane_protocol::VirtualDisplayLayout::default() {
            self.prefs.virtual_display_layouts.remove(host_id);
        } else {
            self.prefs.virtual_display_layouts.insert(host_id.to_owned(), pref.layout);
        }
        self.save_preferences();
    }

    /// Toggles the per-host enable virtual display switch from either Settings or Control Center.
    pub fn set_virtual_display_enabled(&mut self, host_id: &str, enabled: bool) {
        if self.prepare_preferences().is_err() { return; }
        let mut pref = self.virtual_display_pref(host_id);
        pref.enabled = enabled;
        self.save_virtual_display_pref(host_id, pref);
        if !self.is_host_connected_for(host_id) || !self.host_virtual_display {
            return;
        }
        self.request_virtual_display_in(enabled.then_some(pref.mode), pref.layout);
    }

    /// Saves the preferred resolution and refresh rate for `host_id`, applying
    /// it immediately if connected and the virtual display is currently active.
    pub fn set_virtual_display_mode(
        &mut self,
        host_id: &str,
        mode: deskpane_protocol::DisplayMode,
    ) {
        if self.prepare_preferences().is_err() { return; }
        let mut pref = self.virtual_display_pref(host_id);
        pref.mode = mode;
        self.save_virtual_display_pref(host_id, pref);
        if self.is_host_connected_for(host_id)
            && let Some(layout) = self.vd_auto_apply.edit_layout(self.virtual_display.as_ref(), pref)
        {
            self.request_virtual_display_in(Some(mode), layout);
        }
    }

    /// The layout chosen for the virtual display of this Host.
    pub fn virtual_display_layout(&self) -> deskpane_protocol::VirtualDisplayLayout {
        self.session_host_id()
            .map(|id| self.virtual_display_pref(id).layout)
            .unwrap_or_default()
    }

    /// Remembers `layout` for `host_id`. Applies it to a display that exists.
    pub fn set_virtual_display_layout_for(
        &mut self,
        host_id: &str,
        layout: deskpane_protocol::VirtualDisplayLayout,
    ) {
        if self.prepare_preferences().is_err() { return; }
        let mut pref = self.virtual_display_pref(host_id);
        pref.layout = layout;
        self.save_virtual_display_pref(host_id, pref);
        if self.is_host_connected_for(host_id)
            && self.vd_auto_apply.edit_layout(self.virtual_display.as_ref(), pref).is_some()
        {
            self.request_virtual_display_in(Some(pref.mode), layout);
        }
    }

    /// Remembers `layout` for the active session Host. Applies it to a display that exists.
    pub fn set_virtual_display_layout(&mut self, layout: deskpane_protocol::VirtualDisplayLayout) {
        let Some(id) = self.session_host_id().map(str::to_owned) else { return };
        self.set_virtual_display_layout_for(&id, layout);
    }

    /// Removes the virtual display and clears the persisted enable switch so
    /// it does not immediately re-enable itself.
    pub fn remove_virtual_display(&mut self, host_id: &str) {
        if self.prepare_preferences().is_err() { return; }
        let mut pref = self.virtual_display_pref(host_id);
        pref.enabled = false;
        self.save_virtual_display_pref(host_id, pref);
        if self.is_host_connected_for(host_id) && self.can_manage_virtual_display() {
            self.request_virtual_display_in(None, pref.layout);
        }
    }

    /// Toolbar `+` button: creates and selects an extended virtual display
    /// using the saved per-host mode, respecting driver capacity (1) and
    /// preventing duplicate clicks while a request is in flight.
    pub fn add_extended_virtual_display(&mut self) {
        let Some(host_id) = self.session_host_id().map(str::to_owned) else { return };
        let (enabled, _) = crate::model::virtual_display::add_extend_button(
            self.host_link().is_connected(),
            self.host_virtual_display,
            self.virtual_display.as_ref(),
            self.can_manage_virtual_display(),
        );
        if !enabled {
            return;
        }
        let pref = self.virtual_display_pref(&host_id);
        self.request_virtual_display_in(
            Some(pref.mode),
            deskpane_protocol::VirtualDisplayLayout::Extend,
        );
    }

    /// Adds the virtual display on connect (if saved) or mid-session when the
    /// Host reports it has no remaining displays, see `virtual_display::AutoApply`.
    fn maybe_auto_apply_virtual_display(&mut self) {
        if !self.host_link().is_connected() || !self.host_virtual_display {
            return;
        }
        let Some(pref) = self.session_host_id().map(|id| self.virtual_display_pref(id)) else { return };
        if let Some(request) = self.vd_auto_apply.next_request(
            self.virtual_display.as_ref(),
            pref,
            self.can_manage_virtual_display(),
        ) {
            self.vd_log.request(request.mode.map(|_| request.layout));
            self.host_client.send(WireMessage::v1(MessageBody::VirtualDisplay(request)));
        }
    }

    pub fn select_remote_display(&mut self, host_id: &str, display_id: String) {
        let Some(host) = self.host(host_id).cloned() else {
            return;
        };
        if !self.displays_for(&host).iter().any(|d| d.id == display_id) {
            return;
        }
        if self.is_host_connected_for(host_id) {
            self.selected_display_id = Some(display_id.clone());
            self.host_client
                .send(WireMessage::v1(MessageBody::SelectDisplay(SelectDisplay {
                    display_id: display_id.clone(),
                })));
            if self.video_router.network_video_active {
                // Stop the previous stream explicitly: a capture
                // replacement does not end a relay audio stream, and
                // a failed reopen must not leave it running.
                self.stop_network_audio_stream();
                self.start_active_network_video_stream(restart_audio_after_display_change(
                    self.host_supports_audio_stream,
                    self.profile(Surface::Session).audio.muted,
                ));
            }
        }
        if self.set_visit_display(host_id, &display_id) {
            return;
        }
        self.pairings.set_display(host_id, display_id);
        self.store_data = self.pairings.shown();
        self.sync_selected_host_standby_prefs();
    }

    /// Off here, though the file may still say on.
    pub fn clipboard_off_unsaved(&self, host_id: &str) -> bool {
        self.pairings.store().has_unsaved_off(host_id)
            && !(self.is_host_connected_for(host_id) && self.clipboard_state.is_on())
    }

    pub(super) fn clipboard_off_on_host(&self) -> bool {
        self.host_client.clipboard_off_on_host()
    }

    pub fn set_clipboard_sync(&mut self, host_id: &str, mut enabled: bool) {
        if !self.store_data.hosts.iter().any(|h| h.host_id == host_id) {
            return;
        }
        if self.is_host_connected_for(host_id) {
            if !self.desktop_access.clipboard {
                return;
            }
            let change_count = self.local_clipboard.change_count();
            let msg = self.clipboard_controller.set_enabled(enabled, change_count);
            self.send_control(msg.into_iter().collect());
            self.file_clipboard_controller.reset();
            // Sync is on only if the Host hears of it. Otherwise it stays off
            // everywhere, and the user turns it on again. Off always counts:
            // if it cannot be sent, the session ends.
            if enabled && !self.host_client.sync_is_on() {
                enabled = false;
                self.clipboard_controller.set_enabled(false, change_count);
                self.sync_clipboard_access();
                let message = tr::clipboard_sync_not_enabled();
                self.push_notice(NoticeLevel::Warning, message.into());
                self.push_session_toast(NoticeLevel::Warning, message);
            }
            self.clipboard_state = if enabled {
                ClipboardSyncState::On { last_synced_at: self.clipboard_controller.last_synced_at }
            } else {
                ClipboardSyncState::Off
            };
        }
        self.pairings.set_clipboard(host_id, enabled);
        self.store_data = self.pairings.shown();
        self.sync_selected_host_standby_prefs();
    }

    pub(super) fn needs_control_grant(&self) -> bool {
        self.host_link().is_connected() && self.desktop_access.input && !self.host_control_enabled
    }

    pub(super) fn start_control_waits_for_picture(&self) -> bool {
        // Only a click with a usable picture can transfer ownership. An
        // existing grant can still wait for a display to come online.
        self.needs_control_grant() && !self.input_controller.video_signal_active
    }

    pub fn set_control_state(&mut self, desired: ControlState) {
        // Reasserting an existing intent on a dark desktop still sends the
        // inactive awaiting_picture status. A viewer must not arm a new intent.
        if desired == ControlState::Controlling
            && self.desired_control_state() != ControlState::Controlling
            && self.start_control_waits_for_picture()
        {
            return;
        }
        self.resume_on_canvas_click = false;
        if desired == ControlState::Controlling && self.host_link().is_connected() && !self.desktop_access.input {
            self.push_session_toast(NoticeLevel::Warning, tr::host_input_disabled());
            return;
        }
        let selected_id = self.session_host_id().map(str::to_owned);
        match self.lifecycle.set_control_state(desired, selected_id.as_deref()) {
            Some(SessionCommand::PromptPairing) => {
                self.release_hint_until = None;
                self.push_session_toast(
                    NoticeLevel::Warning,
                    tr::pair_before_control(),
                );
            }
            Some(SessionCommand::ConnectHost(host_id)) => {
                self.session_mode_was_control = true;
                self.release_hint_until = None;
                self.connect_host_by_id(&host_id);
            }
            Some(SessionCommand::DisconnectHost { .. }) => {
                self.disconnect_host();
            }
            None => {
                if desired == ControlState::Controlling {
                    self.session_mode_was_control = true;
                    if self.lifecycle.host_link.is_connected() {
                        self.release_hint_until = Some(Instant::now() + Duration::from_secs(3));
                    }
                } else {
                    self.release_hint_until = None;
                }
            }
        }
        self.apply_control_intent();
    }

    fn apply_control_intent(&mut self) {
        let msgs = self.input_controller.set_user_control_enabled(
            self.lifecycle.desired_control_state == ControlState::Controlling,
        );
        self.send_control(msgs);
        self.maybe_auto_apply_virtual_display();
        self.reconcile_cursor_mode();
    }

    pub fn set_session_window_focused(&mut self, focused: bool) {
        self.clipboard_owner.window_focus(focused);
        if focused { self.desktop_used = Instant::now(); }
        let msgs = self.input_controller.set_window_focused(focused);
        self.host_client.send_batch(msgs);
        if self.cursor_state.window_focused != focused {
            self.stream.retire_presentations();
        }
        self.cursor_state.window_focused = focused;
        if !focused {
            self.cursor_state.clear_pointer();
            self.clipboard_controller.window_left();
        }
        self.bridge.set_window_active(focused);
        let generation = self.cursor_visibility.generation();
        self.sync_native_control_hooks();
        if focused && self.cursor_visibility.generation() == generation {
            // The native cursor may have been restored out of band while
            // inactive (resign key / app deactivate). Re-assert the desired
            // state so Rust and the native side cannot drift apart.
            self.force_cursor_visibility();
        }
    }

    /// Consume a native cursor restore recorded synchronously by the
    /// bridge callback, before the pointer state for this dispatch is
    /// applied. This keeps a direct re-entry that stops moving from
    /// being cleared by the queued notification afterwards.
    pub(super) fn consume_pending_cursor_restore(&mut self) {
        if let Some(generation) = self.bridge.shared().take_pending_cursor_restore() {
            self.apply_cursor_restore(generation);
        }
    }

    /// Canvas movement alone cannot report a window exit.
    pub fn pointer_left_window(&mut self) {
        self.consume_pending_cursor_restore();
        self.cursor_state.clear_pointer();
        self.sync_native_control_hooks();
    }

    /// The Swift fallback restored the system cursor because the pointer
    /// left the key window, with no GPUI exit or focus change. The hide
    /// generation decides whether this restore is current; a re-entry
    /// confirmed before it arrived is preserved and re-hidden by the sync.
    pub fn native_cursor_restored_outside_window(&mut self, generation: u64) {
        self.apply_cursor_restore(generation);
        self.sync_cursor_visibility();
    }

    fn apply_cursor_restore(&mut self, generation: u64) {
        if !self.cursor_visibility.owns_hide(generation) {
            return;
        }
        if self.remote_cursor_owner.is_some() {
            self.invalidate_remote_cursor();
            self.cursor_state.clear_pointer();
            self.cursor_visibility.note_unhidden();
        } else {
            self.cursor_state
                .on_native_restore_outside_window(generation, &mut self.cursor_visibility);
        }
    }

    fn desktop_pointer_move(&mut self, in_video: bool) {
        self.consume_pending_cursor_restore();
        if in_video && self.cursor_state.window_focused && self.remote_cursor_owner.is_some() {
            self.invalidate_remote_cursor();
            self.cursor_visibility.change_owner();
        }
    }

    pub fn update_pointer_state(&mut self, in_video_rect: bool, over_hud: bool) {
        self.desktop_pointer_move(in_video_rect);
        self.cursor_state.record_pointer_update(in_video_rect, over_hud);
        self.sync_native_control_hooks();
    }

    /// Root-window move: update only the video-rect flag, preserving the
    /// HUD flag that the HUD's own hover handler owns.
    pub fn set_pointer_in_video(&mut self, in_video_rect: bool) {
        self.desktop_pointer_move(in_video_rect);
        if in_video_rect != self.cursor_state.pointer_in_video_rect {
            self.cursor_state.pointer_in_video_rect = in_video_rect;
            self.cursor_state.pointer_epoch = self.cursor_state.pointer_epoch.saturating_add(1);
        }
        self.sync_native_control_hooks();
    }

    pub fn set_cursor_mode(&mut self, mode: CursorMode) {
        self.cursor_state.mode = mode;
        self.sync_native_control_hooks();
    }

    pub fn send_ctrl_alt_del(&mut self) {
        let msgs = self.input_controller.build_ctrl_alt_del();
        if msgs.is_empty() {
            return;
        }
        self.host_client.send_batch(msgs);
        self.push_session_toast(NoticeLevel::Info, tr::sent_ctrl_alt_del());
    }

    pub fn toggle_active_fullscreen(cx: &mut App) {
        if let Some(handle) = cx.active_window() {
            cx.defer(move |cx| {
                let _ = handle.update(cx, |_, window, _| {
                    if window.is_simple_fullscreen() {
                        window.toggle_simple_fullscreen();
                    } else {
                        window.toggle_fullscreen();
                    }
                });
            });
        }
    }

    pub fn enter_local_controls(&mut self) {
        if self.input_controller.pointer_down() {
            self.host_client.send_batch(self.input_controller.release_all("local_controls"));
        }
        self.update_pointer_state(false, true);
    }

    pub(super) fn set_status_open(&mut self, open: bool) {
        self.status_open = open;
        if open {
            self.host_client.send_batch(self.input_controller.release_all("session_status"));
            self.enter_local_controls();
        }
        self.sync_native_control_hooks();
    }

    pub fn toggle_control_center(&mut self) {
        self.status_open = false;
        self.hud_visible = !self.hud_visible;
        if self.hud_visible {
            self.host_client.send_batch(self.input_controller.release_all("control_center"));
        }
        self.sync_native_control_hooks();
    }

    /// Call after every change of what `clipboard_access` depends on.
    fn sync_clipboard_access(&mut self) {
        self.clipboard_access().sync();
        self.with_images(SessionImages::sync);
    }

    /// See `Access::hold`.
    fn hold_clipboard(&mut self) -> Option<Held> {
        let held = self.clipboard_access().hold();
        #[cfg(all(test, deskpane_isolated_tests))]
        paste_tests::after_hold(held.is_some(), self.access.lease.permitted());
        self.with_images(SessionImages::sync);
        held
    }

    fn clipboard_access(&mut self) -> Access<'_> {
        Access {
            allowed: self.clipboard_controller.connected
                && self.clipboard_controller.enabled
                && self.host_control_enabled
                && self.input_controller.has_control(),
            focused: self.input_controller.window_focused,
            state: &mut self.access,
            owner: &mut self.clipboard_owner,
            client: &self.host_client,
            clip: &mut self.clipboard_controller,
            files: &mut self.file_clipboard_controller,
            local: &mut *self.local_clipboard,
            host: self.media_host_id.as_deref(),
        }
    }

    fn with_images<T>(&mut self, act: impl FnOnce(&mut SessionImages, &mut images::Session) -> T) -> T {
        act(&mut self.images, &mut images::Session {
            client: &self.host_client,
            clip: &mut self.clipboard_controller,
            lease: &self.access.lease,
            local: &mut *self.local_clipboard,
            text_grant: self.access.grant.as_ref(),
            pressure: &self.video_pressure,
        })
    }

    fn note_synced(&mut self) {
        self.clipboard_state = ClipboardSyncState::On { last_synced_at: self.clipboard_controller.last_synced_at };
    }

    /// Tells the Host about files that the user copied since the last look.
    fn offer_local_files(&mut self, count: i64) {
        if !self.file_clipboard_controller.is_authorized() {
            return;
        }
        if let Some(msg) = self
            .file_clipboard_controller
            .poll_local_files(count, || self.local_clipboard.read_files())
        {
            let MessageBody::FileClipboardUpdate(offer) = &msg.body else { return };
            let id = offer.update_id.clone();
            // The Host does not know files whose offer never leaves.
            if self.file_clipboard_controller.grant()
                .is_some_and(|grant| self.host_client.send_file_clipboard(grant, msg))
            {
                self.clipboard_controller.paste.offered(count, id);
                self.clipboard_state = ClipboardSyncState::On {
                    last_synced_at: self.file_clipboard_controller.last_synced_at,
                };
            }
        }
    }

    /// Sends what the user copied since the last look. Returns whether text left.
    fn send_local_copy(&mut self, held: &Held) -> bool {
        let sent = self.with_images(|images, session| images.send_copy(session, held));
        self.note_sent(sent)
    }

    fn send_news(&mut self, news: Option<News>) {
        let sent = self.with_images(|images, session| images.send(session, news));
        self.note_sent(sent);
    }

    fn note_sent(&mut self, sent: Sent) -> bool {
        if sent == Sent::Text && self.input_controller.paste_waiting_since().is_some() {
            self.clipboard_access().text_enqueued();
        }
        if sent == Sent::TextTooLarge {
            self.push_session_toast(NoticeLevel::Warning, tr::copied_text_too_large());
        }
        sent == Sent::Text
    }

    /// Sends or gives up a paste that waits for the Host's clipboard.
    fn settle_paste(&mut self) {
        self.settle_paste_at(Instant::now());
    }

    fn settle_paste_at(&mut self, now: Instant) {
        if self.input_controller.take_overtaken_paste() {
            self.push_session_toast(NoticeLevel::Warning, tr::paste_overtaken());
        }
        let held = self.hold_clipboard();
        if held.is_none() && self.access.lease.permitted() {
            // Another process is busy with the clipboard. Look again soon.
            return;
        }
        // Access can return between the poll and settlement. The earlier
        // shortcut still belongs to the lease under which it was pressed.
        let uncertain = self.input_controller.paste_waiting_since().is_some()
            && self.clipboard_controller.unconfirmed()
            && match self.clipboard_access().cancel_expired_paste() {
                Some(stopped) => !stopped,
                None => held.is_none()
                    && (self.clipboard_controller.paste.outcome() != Some(Paste::Wait) || !self.cancel_busy_text()),
            };
        let (news, settled) = paste::settle(
            &mut self.input_controller,
            &mut self.clipboard_controller,
            &mut GuardedClipboard {
                local: &mut *self.local_clipboard,
                client: &self.host_client,
                grant: self.access.grant.as_ref(),
            },
            &self.access.lease,
            now,
        );
        self.send_news(news);
        match settled {
            Some(Settled::Send(msgs)) => self.host_client.send_batch(msgs),
            Some(Settled::Wait(waited)) if waited > Duration::from_millis(400) => {
                self.push_session_toast(NoticeLevel::Info, tr::paste_waiting());
            }
            Some(Settled::Refuse(reason)) => self.explain_refused_paste(reason, uncertain),
            Some(Settled::Wait(_)) | None => {}
        }
    }

    fn cancel_busy_text(&mut self) -> bool {
        !self.with_images(|images, session| images.is_sending(session))
            && self.clipboard_access().cancel_busy_text()
    }

    fn explain_refused_paste(&mut self, reason: Undelivered, uncertain: bool) {
        let message = match reason {
            Undelivered::TooLarge => tr::paste_text_too_large(),
            Undelivered::ImageTooLarge => tr::paste_image_too_large(),
            Undelivered::Failed if uncertain => tr::paste_delivery_unconfirmed(),
            Undelivered::Failed => tr::paste_not_delivered(),
            Undelivered::TextStopped => tr::paste_text_stopped(),
        };
        self.push_session_toast(NoticeLevel::Warning, message);
    }

    /// Re-send the desired cursor visibility unconditionally. Used after
    /// activation, when the native side may have restored the cursor while
    /// the window was inactive.
    fn force_cursor_visibility(&mut self) {
        self.apply_cursor_visibility(true);
    }

    pub fn sync_native_control_hooks(&mut self) {
        // A newer notice can replace the hint before the picture or grant arrives.
        if self.session_toast.as_ref().is_some_and(|toast| toast.control_wait)
            && !self.start_control_waits_for_picture()
        {
            self.session_toast = None;
        }
        self.sync_clipboard_access();
        let controlling = self.effective_control_state() == ControlState::Controlling;
        self.cursor_state.host_connected = self.lifecycle.host_link.is_connected();
        self.cursor_state.control_active = controlling;

        // The backdrop intercepts canvas moves. Wait for a fresh canvas position
        // before hiding the cursor again, especially after dismissal on the toolbar.
        if self.hud_visible {
            self.cursor_state.pointer_in_video_rect = false;
        }
        self.sync_cursor_visibility();

        let should_capture_keys =
            self.input_controller.is_forwarding_active() && !self.hud_visible && !self.status_open;
        let next_key_capture = (should_capture_keys, self.forward_system_shortcuts);
        if next_key_capture != self.last_key_capture {
            self.last_key_capture = next_key_capture;
            self.bridge
                .set_key_capture(next_key_capture.0, next_key_capture.1);
        }
    }

    // Native cursor visibility is shared across windows. A late blur or
    // release from one app must not unhide another app's pointer.
    pub(super) fn set_remote_cursor_hidden(&mut self, cursor: &Rc<RemoteCursor>, host: &str, hidden: bool) {
        self.consume_pending_cursor_restore();
        let owns = self.remote_cursor_owner.as_ref().is_some_and(|owner| Rc::ptr_eq(owner, cursor));
        if hidden && cursor.over_frame.get() && self.prefs.profile(Some(host)).hide_cursor {
            if !owns {
                self.invalidate_remote_cursor();
                self.cursor_state.clear_pointer();
                self.remote_cursor_owner = Some(cursor.clone());
                self.cursor_visibility.change_owner();
            }
        } else if owns {
            self.remote_cursor_owner = None;
            self.cursor_visibility.change_owner();
        }
        self.sync_cursor_visibility();
    }

    fn invalidate_remote_cursor(&mut self) {
        if let Some(owner) = self.remote_cursor_owner.take() {
            owner.invalidate();
        }
    }

    fn should_hide_cursor(&self) -> bool {
        self.remote_cursor_owner.is_some()
            || self.cursor_state.appearance() == LocalCursorAppearance::Hidden
    }

    fn sync_cursor_visibility(&mut self) {
        self.apply_cursor_visibility(false);
    }

    fn apply_cursor_visibility(&mut self, force: bool) {
        self.consume_pending_cursor_restore();
        // Only the presentation receipt for this video generation describes
        // the visible desktop. Requests, status and queued draws can all race it.
        if self.network_video_active() && self.host_local_synced_cursor {
            self.cursor_state.mode = if self.stream.presented_cursor() {
                CursorMode::RemoteOnly
            } else {
                CursorMode::LocalSynced
            };
        }
        let hidden = self.should_hide_cursor();
        let epoch = self.cursor_state.pointer_epoch;
        let change = if force {
            Some(self.cursor_visibility.force(hidden, epoch))
        } else {
            self.cursor_visibility.update(hidden, epoch)
        };
        if let Some((hidden, generation)) = change {
            self.bridge.set_cursor_hidden(hidden, generation);
        }
    }

    // MARK: - Audio Actions

    pub fn toggle_audio_mute(&mut self) {
        let muted = !self.profile(Surface::Session).audio.muted;
        self.set_audio_muted(muted, Surface::Session);
    }

    /// Set the mute preference on one surface and keep this session's
    /// audio stream in step: muting stops it, unmuting starts it once
    /// when video is active. Both mute entry points go through here.
    /// The stream is touched only when the surface edits the current
    /// session's device; muting a device that is not playing must
    /// never stop or start the active session's audio.
    pub fn set_audio_muted(&mut self, muted: bool, surface: Surface) {
        let current = self.profile_id(surface) == self.media_host_id.as_deref()
            && self.media_host_id.is_some();
        self.edit_profile(surface, |p| p.audio.muted = muted);
        if !current {
            return;
        }
        if muted {
            self.stop_network_audio_stream();
        } else if self.video_router.network_video_active && !self.video_router.network_audio_active {
            self.start_network_audio_stream();
        }
    }

    fn stop_network_audio_stream(&mut self) {
        if !self.video_router.network_audio_active {
            return;
        }
        self.video_router.network_audio_active = false;
        self.requested_audio = None;
        self.actual_audio = None;
        if self.lifecycle.host_link.is_connected() {
            self.host_client.send(WireMessage::v1(MessageBody::StopAudioStream(
                StopAudioStream { stream_id: self.audio_stream_id },
            )));
        }
        self.bridge.stop_network_audio();
    }

    pub fn retry_audio_permission(&mut self) {
        self.bridge.retry_audio_permission();
        self.audio_snapshot = self.bridge.audio_snapshot();
    }

    // MARK: - Helpers

    pub fn push_notice(&mut self, level: NoticeLevel, message: String) {
        self.notices.insert(
            0,
            AppNotice {
                level,
                message,
                created_at: Instant::now(),
                control_wait: false,
            },
        );
        self.notices.truncate(20);
    }

    pub fn push_session_toast(&mut self, level: NoticeLevel, message: impl Into<String>) {
        self.session_toast = Some(AppNotice {
            level,
            message: message.into(),
            created_at: Instant::now(),
            control_wait: false,
        });
    }

    fn record_active_session_history(&mut self) {
        let Some(started) = self.session_started_at else {
            return;
        };
        let duration_secs = started.elapsed().as_secs();
        if duration_secs < 2 {
            return;
        }
        let host_id = self
            .lifecycle
            .active_host_id
            .clone()
            .or_else(|| self.media_host_id.clone())
            .unwrap_or_else(|| "local".to_string());
        let host_name = self
            .store_data
            .hosts
            .iter()
            .find(|h| h.host_id == host_id)
            .map(|h| h.host_name.clone())
            .unwrap_or_else(|| "Host".to_string());
        let started_unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() as i64 - duration_secs as i64)
            .unwrap_or(0);
        let entry = SessionHistoryEntry {
            host_id,
            host_name,
            started_at_unix: started_unix,
            duration_secs,
            mode_label: if self.session_mode_was_control {
                "control".to_string()
            } else {
                "view_only".to_string()
            },
        };
        self.history_store.record(entry);
        self.session_history = self.history_store.load();
    }

    pub fn open_or_focus_session_window(&mut self, control_mode: ControlState, cx: &mut Context<Self>) {
        if !self.selected_is_live() {
            self.push_notice(NoticeLevel::Info, tr::leave_session_first().into());
            self.focus_session_window(cx);
            self.push_session_toast(NoticeLevel::Info, tr::leave_session_first());
            cx.notify();
            return;
        }
        if self.awaiting_desktop {
            return;
        }
        if self.host_link().is_connected() && !self.desktop_access.input {
            self.focus_session_window(cx);
            return;
        }
        // Reopening a viewer must not arm a takeover before its first picture.
        if control_mode == ControlState::Controlling && self.start_control_waits_for_picture() {
            self.session_toast = Some(AppNotice {
                level: NoticeLevel::Info,
                message: tr::waiting_frame().into(),
                created_at: Instant::now(),
                control_wait: true,
            });
            self.show_session_window(cx);
            return;
        }
        // A connection that is already established can start video synchronously
        // below, before show_session_window creates the viewer.
        self.awaiting_desktop = self.session_window.is_none();
        let selected_id = self.selected_host_id.clone();
        self.resume_on_canvas_click = false;
        match control_mode {
            ControlState::Controlling => {
                match self.lifecycle.enter_desktop(selected_id.as_deref()) {
                    Some(SessionCommand::PromptPairing) => {
                        self.awaiting_desktop = false;
                        self.push_notice(
                            NoticeLevel::Info,
                            tr::pair_or_view().to_string(),
                        );
                        return;
                    }
                    Some(SessionCommand::ConnectHost(host_id)) => {
                        self.session_mode_was_control = true;
                        self.connect_host_by_id(&host_id);
                    }
                    Some(SessionCommand::DisconnectHost { .. }) => {
                        self.disconnect_host();
                    }
                    None => {
                        self.session_mode_was_control = true;
                        if self.lifecycle.host_link.is_connected() {
                            self.release_hint_until = Some(Instant::now() + Duration::from_secs(3));
                            if self.video_router.preference == VideoSourcePreference::NetworkIroh
                                && !self.video_router.network_video_active
                                && self.host_supports_video_stream
                            {
                                let start_audio = self.host_supports_audio_stream
                                    && !self.video_router.network_audio_active;
                                self.start_active_network_video_stream(start_audio);
                            }
                        }
                    }
                }
            }
            ControlState::ViewOnly | ControlState::Paused => {
                let connect_for_network = self.is_network_video_selected();
                if let Some(SessionCommand::ConnectHost(host_id)) = self
                    .lifecycle
                    .enter_view_only_with_host(selected_id.as_deref(), connect_for_network)
                {
                    self.connect_host_by_id(&host_id);
                } else if connect_for_network
                    && self.lifecycle.host_link.is_connected()
                    && !self.video_router.network_video_active
                    && self.host_supports_video_stream
                {
                    let start_audio =
                        self.host_supports_audio_stream && !self.video_router.network_audio_active;
                    self.start_active_network_video_stream(start_audio);
                }
                self.release_hint_until = None;
            }
        }

        self.apply_control_intent();

        // Only a new remote session needs Welcome. Local previews and existing
        // windows (including a reconnect) keep their own lifecycle.
        if self.awaiting_desktop && self.host_link().is_connecting() {
            cx.notify();
            return;
        }
        self.show_session_window(cx);
    }

    fn show_session_window(&mut self, cx: &mut Context<Self>) {
        if self.session_started_at.is_none() {
            self.session_started_at = Some(Instant::now());
        }

        if self.focus_session_window(cx) {
            cx.notify();
            return;
        }

        let ctrl_entity = cx.entity().clone();
        let bounds = Bounds::centered(None, size(px(1440.0), px(900.0)), cx);
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            window_min_size: Some(size(px(800.0), px(520.0))),
            // A visible viewer can be unfocused. Occlusion still stops video,
            // and the system power and thermal limits are left intact.
            inactive_frame_interval: None,
            titlebar: Some(super::chrome::title_bar(
                tr::session_window_title(),
                point(px(14.0), px(14.0)),
            )),
            show: !super::chrome::hidden(),
            focus: !super::chrome::hidden(),
            ..Default::default()
        };

        let weak_self = cx.weak_entity();
        let opening = gpui_kit::open_window(options, cx, move |window, cx| {
            let win_handle = window.window_handle();
            #[cfg(target_os = "macos")]
            super::dock::native_window(window, false);
            let _ = weak_self.update(cx, |this, cx| {
                this.desktop_used = Instant::now();
                this.awaiting_desktop = false;
                this.session_window = Some(win_handle);
                cx.notify();
            });
            cx.new(|cx| crate::ui::session_window::SessionWindowView::new(ctrl_entity, window, cx))
        });
        cx.spawn(async move |this, cx| {
            if let Err(error) = opening.await {
                tracing::warn!(%error, "failed to open session window");
                let _ = this.update(cx, |ctrl, cx| {
                    if ctrl.awaiting_desktop && ctrl.session_window.is_none() {
                        ctrl.exit_desktop_session("session_window_failed", cx);
                        ctrl.main_notice = Some(tr::session_window_failed());
                        cx.notify();
                    }
                });
            }
        }).detach();
        cx.notify();
    }
}

pub fn transport_kind_for_host(host: &PairedHostRecord) -> TransportKind {
    TransportKind::infer_from_address(&host.address)
}

/// The computer name for a Host that was saved without a name.
fn missing_name(host: &PairedHostRecord, welcome_name: &str) -> Option<Change> {
    let name = welcome_name.trim();
    let unnamed = |name: &str| name == deskpane_host::config::UNNAMED;
    (cfg!(target_os = "linux") && unnamed(&host.host_name) && !name.is_empty() && !unnamed(name))
        .then(|| Change::Name { host: host.clone(), name: name.to_owned() })
}

fn mcp_desktop_session_snapshot(
    session_open: bool,
    session_host_id: Option<&str>,
    pairing: Option<uuid::Uuid>,
    control_state: ControlState,
) -> Option<crate::mcp::sessions::DesktopSessionSnapshot> {
    let pairing_generation = pairing?;
    session_open
        .then_some(session_host_id)
        .flatten()
        .map(|host_id| crate::mcp::sessions::DesktopSessionSnapshot {
            pairing_generation,
            host_id: host_id.to_string(),
            control_state,
        })
}

#[cfg(test)]
mod tests {
    use super::{
        DesktopAfterUnpair::*, PendingPair, desktop_after_unpair, restart_audio_after_display_change,
        retained_window_session_ids, should_auto_select_network_video, should_notify_ui,
        start_audio_allowed,
    };

    #[test]
    fn display_change_restarts_audio_from_preference_not_stale_active_state() {
        // A stale network_audio_active=true after an audio Error must
        // not suppress the restart; host support and the mute
        // preference gate it.
        assert!(restart_audio_after_display_change(true, false));
        assert!(!restart_audio_after_display_change(false, false));
        assert!(!restart_audio_after_display_change(true, true));
    }

    #[test]
    fn muted_sessions_never_start_network_audio() {
        assert!(start_audio_allowed(true, false, false));
        assert!(!start_audio_allowed(true, true, false));
        assert!(!start_audio_allowed(false, false, false));
        assert!(!start_audio_allowed(true, false, true));
    }
    use crate::model::state::VideoSourcePreference;

    // A Pong can precede the disk commit. Subscribe before checking the
    // published pairing so a grant between the two cannot be missed.
    #[cfg(all(deskpane_isolated_tests, target_os = "macos"))]
    pub(super) async fn wait_for_clipboard_grant(
        host: &deskpane_host::session::HostRuntime,
        session: impl std::future::Future<Output = ()>,
    ) {
        let mut changes = host.control_tx.subscribe();
        let published = async {
            while !host.state.lock().await.paired_clients.iter()
                .any(|peer| peer.client_id == "client" && peer.clipboard_enabled)
            {
                changes.recv().await.unwrap();
            }
        };
        tokio::select! {
            _ = session => panic!("Host closed before the clipboard grant"),
            result = tokio::time::timeout(std::time::Duration::from_secs(3), published) =>
                result.expect("Host did not publish the clipboard grant for client"),
        }
    }

    #[test]
    fn unpair_does_not_follow_selection_to_another_session() {
        for selected in [false, true] {
            assert_eq!(desktop_after_unpair("idle", selected, true, Some("live")), Keep);
            assert_eq!(desktop_after_unpair("live", selected, true, Some("live")), Exit);
            assert_eq!(desktop_after_unpair("idle", selected, true, None), Keep);
        }
        assert_eq!(desktop_after_unpair("idle", true, false, Some("idle")), RefreshStandby);
        assert_eq!(desktop_after_unpair("idle", false, false, Some("live")), Keep);
    }

    #[test]
    fn unpair_leaves_the_other_desktop_terminal_and_transfer_windows_open() {
        use gpui_kit::{AnyWindowHandle, Empty, TestAppContext};
        use std::collections::HashMap;

        // Headless GPUI windows use real handles without starting any transport.
        let mut app = TestAppContext::single();
        let mut open = || -> AnyWindowHandle { app.add_window(|_, _| Empty).into() };
        let desktop = open();
        let terminal = open();
        let transfer = open();
        let mut terminals = HashMap::from([("live".into(), terminal), ("idle".into(), open())]);
        let mut transfers = HashMap::from([("live".into(), transfer), ("idle".into(), open())]);
        assert_eq!(desktop_after_unpair("idle", true, true, Some("live")), Keep);
        app.update(|cx| super::close_host_windows("idle", [&mut terminals, &mut transfers], cx));
        app.run_until_parked();
        assert_eq!(terminals, HashMap::from([("live".into(), terminal)]));
        assert_eq!(transfers, HashMap::from([("live".into(), transfer)]));
        let remaining = app.windows();
        assert_eq!(remaining.len(), 3);
        for handle in [desktop, terminal, transfer] {
            assert!(remaining.contains(&handle));
        }
    }

    #[test]
    fn unpair_blocks_only_older_approval_for_that_host() {
        let request = || PendingPair::new("iroh:fixture".into());
        let mut stale = request();
        stale.removed.insert("idle".into());
        assert!(stale.target_for("idle").is_none());
        let mut other = request();
        other.removed.insert("idle".into());
        assert!(other.target_for("live").is_some());
        assert!(request().target_for("idle").is_some());
    }

    #[test]
    fn desktop_access_respects_negotiation_even_when_control_resumes() {
        let mut caps = deskpane_protocol::Capabilities::default();
        let legacy = super::DesktopAccess::negotiated(&caps, true);
        assert!(legacy.input_enabled(true) && legacy.clipboard);
        assert!(!legacy.input_enabled(false));
        // A Host without a display is only of use if it can add one.
        assert!(!super::DesktopAccess::negotiated(&caps, false).available);
        caps.virtual_display = true;
        assert!(super::DesktopAccess::negotiated(&caps, false).input_enabled(true));
        caps.virtual_display = false;

        caps.keyboard = false;
        caps.mouse_absolute = false;
        caps.clipboard_text = false;
        for video in [false, true] {
            caps.video_stream = video;
            let access = super::DesktopAccess::negotiated(&caps, video);
            assert_eq!(access.available, video);
            assert!(!access.input_enabled(true));
            assert!(!access.clipboard);
        }
    }

    #[test]
    fn auto_selects_network_video_when_no_capture_card_or_explicit_override() {
        assert!(should_auto_select_network_video(
            &VideoSourcePreference::Auto,
            None,
            0,
            false
        ));
        assert!(!should_auto_select_network_video(
            &VideoSourcePreference::Auto,
            None,
            1,
            false
        ));
        assert!(!should_auto_select_network_video(
            &VideoSourcePreference::Auto,
            None,
            0,
            true
        ));
        assert!(should_auto_select_network_video(
            &VideoSourcePreference::NetworkIroh,
            None,
            1,
            false
        ));
        assert!(!should_auto_select_network_video(
            &VideoSourcePreference::LocalDevice {
                device_id: "lcc5046b".into(),
            },
            None,
            0,
            false
        ));
        assert!(should_auto_select_network_video(
            &VideoSourcePreference::Auto,
            Some("network"),
            1,
            false
        ));
        assert!(should_auto_select_network_video(
            &VideoSourcePreference::Auto,
            Some("iroh"),
            2,
            false
        ));
        assert!(!should_auto_select_network_video(
            &VideoSourcePreference::NetworkIroh,
            Some("test"),
            0,
            false
        ));
        assert!(!should_auto_select_network_video(
            &VideoSourcePreference::NetworkIroh,
            Some("capture"),
            0,
            false
        ));
    }

    #[test]
    fn unnamed_saved_host_is_replaced_by_computer_name_on_connect() {
        let dir = tempfile::tempdir().unwrap();
        let store = super::PairingStore::new(dir.path().join("pairings.json"));
        let mut data = store.load();
        let make = |id: &str, name: &str| super::PairedHostRecord {
            host_id: id.into(),
            host_name: name.into(),
            address: "192.0.2.1".into(),
            port: 39450,
            cert_fingerprint: "aa".repeat(32),
            auth_token: "tok".into(),
            selected_display_id: None,
            client_id: None,
            wake_interfaces: Vec::new(),
            power_capable: None,
            clipboard_enabled: false,
        };
        data = store.upsert_host(make("h1", deskpane_host::config::UNNAMED), &data).unwrap();
        data = store.upsert_host(make("h2", "My Custom Box"), &data).unwrap();

        let names = [("h1", "  workstation  "), ("h1", " "), ("h2", "OtherName")];
        let changes: Vec<_> = names
            .iter()
            .filter_map(|(id, name)| {
                super::missing_name(data.hosts.iter().find(|h| h.host_id == *id).unwrap(), name)
            })
            .collect();
        assert_eq!(changes.len(), usize::from(cfg!(target_os = "linux")));
        store.save(Some(&data), &changes).unwrap();
        // Persisted to disk.
        let reloaded = store.load();
        assert_eq!(
            reloaded.hosts.iter().find(|h| h.host_id == "h1").unwrap().host_name,
            if cfg!(target_os = "linux") { "workstation" } else { deskpane_host::config::UNNAMED }
        );
    }

    #[test]
    fn mcp_desktop_session_snapshot_is_none_in_standby_and_some_when_open() {
        assert!(super::mcp_desktop_session_snapshot(
            false,
            Some("host-standby"),
            Some(uuid::Uuid::new_v4()),
            super::ControlState::Controlling,
        )
        .is_none());
        let open = super::mcp_desktop_session_snapshot(
            true,
            Some("host-open"),
            Some(uuid::Uuid::new_v4()),
            super::ControlState::Paused,
        )
        .expect("open desktop session must be reported");
        assert_eq!(open.host_id, "host-open");
        assert_eq!(open.control_state, super::ControlState::Paused);
    }

    #[cfg(target_os = "macos")]
    fn paced_frame(sequence: u64) -> crate::bridge::IncomingFrame {
        use objc2_core_video::*;
        use std::ptr::NonNull;
        use std::time::Instant;
        let mut pb: *mut CVPixelBuffer = std::ptr::null_mut();
        let status = unsafe {
            CVPixelBufferCreate(None, 2, 2, kCVPixelFormatType_420YpCbCr8BiPlanarFullRange, None, NonNull::from(&mut pb))
        };
        assert_eq!(status, kCVReturnSuccess);
        crate::bridge::IncomingFrame {
            stream_id: 0,
            pixel_buffer: crate::bridge::SendablePixelBuffer(unsafe {
                objc2_core_foundation::CFRetained::from_raw(NonNull::new_unchecked(pb.cast()))
            }),
            sequence,
            width: 2,
            height: 2,
            pixel_format: kCVPixelFormatType_420YpCbCr8BiPlanarFullRange,
            has_iosurface: false,
            capture_host_time_ns: 0,
            pts_us: 0,
            received_at: Instant::now(),
        }
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn switching_off_wakes_two_held_frames_before_the_next_refresh() {
        use gpui_kit::AppContext as _;
        use std::time::Duration;

        let profile = tempfile::tempdir().unwrap();
        crate::platform::TEST_PROFILE.set(Some(profile.path().to_path_buf()));
        let mut app = gpui_kit::TestAppContext::single();
        app.update(gpui_kit::init);
        let controller = app.new(|cx| super::AppController::new(None, None, cx));
        crate::platform::TEST_PROFILE.set(None);
        let watcher = app.new(|_| 0u32);
        let _sub = watcher.update(&mut app, |_, cx| {
            cx.observe(&controller, |count, _, _| *count += 1)
        });
        controller.update(&mut app, |ctrl, cx| {
            let now = cx.background_executor().now();
            ctrl.media_host_id = Some("test".into());
            ctrl.prefs.host_profiles.insert("test".into(), Default::default());
            ctrl.push_paced_frames(vec![paced_frame(1)], now, 4.0);
            ctrl.push_paced_frames(vec![paced_frame(2)], now, 10.0);
        });
        app.run_until_parked();
        controller.update(&mut app, |ctrl, _| {
            ctrl.edit_profile(super::Surface::Session, |profile| profile.vsync = false);
        });
        app.run_until_parked();
        assert_eq!(watcher.read_with(&app, |n, _| *n), 0);
        for (elapsed, seq) in [(4, 1), (6, 2)] {
            app.executor().advance_clock(Duration::from_millis(elapsed));
            app.run_until_parked();
            assert_eq!(watcher.read_with(&app, |n, _| *n), seq);
            // Simulate the notified window consuming its due picture.
            controller.update(&mut app, |ctrl, cx| {
                let front = ctrl.video_pacer.next_release_at();
                let (frame, _) = ctrl.video_pacer.pop_due(cx.background_executor().now()).unwrap();
                assert_eq!(frame.sequence, u64::from(seq));
                ctrl.signal_pacer_deadline_change(front);
            });
            app.run_until_parked();
        }
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn production_enqueue_restart_notifies_through_notify_ui() {
        // Production path: a picked picture sets the suppression
        // window, then a held frame enters an empty pacing queue.
        // notify_ui(false) must still schedule a render. The
        // controller is built under a temporary TEST_PROFILE so the
        // user's default profile is never read or written.
        use std::time::Instant;
        use crate::ui::controller::AppController;
        use gpui_kit::AppContext as _;
        let profile = tempfile::tempdir().unwrap();
        crate::platform::TEST_PROFILE.set(Some(profile.path().to_path_buf()));
        let mut app = gpui_kit::TestAppContext::single();
        app.update(gpui_kit::init);
        let controller = app.new(|cx| AppController::new(None, None, cx));
        crate::platform::TEST_PROFILE.set(None);
        let frame = paced_frame(1);
        let watcher = app.new(|_cx| 0u32);
        let _sub = watcher.update(&mut app, |_, cx| {
            cx.observe(&controller, |count: &mut u32, _, _| *count += 1)
        });
        controller.update(&mut app, |ctrl, cx| {
            ctrl.video_router.network_video_active = true;
            ctrl.stream.update(
                deskpane_protocol::VideoHealth {
                    epoch: 1,
                    repair: false,
                    input_epoch: None,
                    ordinary: Some(true),
                    preview: None,
                    latest: Some(0),
                    window: None,
                },
                Instant::now(),
                0,
            );
            ctrl.stream.picked(0);
            ctrl.push_paced_frames(vec![frame], Instant::now(), 12.0);
            ctrl.notify_ui(false, cx);
        });
        app.run_until_parked();
        assert_eq!(watcher.read_with(&app, |count, _| *count), 1);
        // A real enqueue into a nonempty queue does not restart: the
        // queue now holds both frames and the count stays at one.
        let second = paced_frame(2);
        controller.update(&mut app, |ctrl, cx| {
            ctrl.push_paced_frames(vec![second], Instant::now(), 12.0);
            assert_eq!(ctrl.video_pacer.len(), 2);
            ctrl.notify_ui(false, cx);
        });
        app.run_until_parked();
        assert_eq!(watcher.read_with(&app, |count, _| *count), 1);
        // Everything the controller persisted went to its own
        // temporary profile, never the user's default directory.
        assert!(profile.path().join("client_prefs.json").exists());
    }

    #[test]
    fn pacer_restart_notifies_inside_the_suppression_interval() {
        // A picked picture less than 100 ms ago suppresses ordinary
        // notifications, but a queue restarting from empty must still
        // render on the next refresh.
        assert!(!should_notify_ui(false, false, true));
        assert!(should_notify_ui(false, true, true));
        assert!(should_notify_ui(true, false, true));
        assert!(should_notify_ui(false, false, false));
    }

    #[test]
    fn retained_window_cleanup_selects_only_the_unpaired_host() {
        let mut hosts = std::collections::HashMap::new();
        hosts.insert("mac_rapp_disconnected".to_string(), "host-a".to_string());
        hosts.insert("mac_rapp_live".to_string(), "host-a".to_string());
        hosts.insert("mac_rapp_other".to_string(), "host-b".to_string());
        let mut found = retained_window_session_ids("host-a", &hosts);
        found.sort();
        assert_eq!(found, vec!["mac_rapp_disconnected", "mac_rapp_live"]);
        assert_eq!(
            retained_window_session_ids("host-b", &hosts),
            vec!["mac_rapp_other"]
        );
        assert!(retained_window_session_ids("host-missing", &hosts).is_empty());
    }
}
