use deskpane_i18n as tr;
use std::time::Instant;

use deskpane_protocol::{DisplayInfo, StreamCursorMode};
use serde::{Deserialize, Serialize};

/// Canonical pseudo-device ID for the primary iroh network video stream (`stream_id = 0`).
pub const NETWORK_VIDEO_DEVICE_ID: &str = "network-stream-0";

/// High-level device availability status (independent from VideoSignal and HostLink).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceStatus {
    Online,
    Offline,
    Connecting,
}

/// Network transport kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransportKind {
    Lan,
    Tailscale,
    Iroh,
}

impl TransportKind {
    pub fn infer_from_address(addr: &str) -> Self {
        let trimmed = addr.trim();
        if trimmed.starts_with(deskpane_iroh::PREFIX) {
            return Self::Iroh;
        }
        if let Ok(ip) = trimmed.parse::<std::net::Ipv4Addr>() {
            let octets = ip.octets();
            // Tailscale CGNAT range: 100.64.0.0/10
            if octets[0] == 100 && (octets[1] & 0b1100_0000) == 64 {
                return Self::Tailscale;
            }
        }
        Self::Lan
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Lan => tr::lan(),
            Self::Tailscale => "Tailscale",
            Self::Iroh => tr::route_direct(),
        }
    }
}

/// Video signal dimension — kept strictly separate from HostLink per UI design spec §5.
#[derive(Debug, Clone, PartialEq)]
pub enum VideoSignal {
    NoDevice,
    NoSignal {
        device_name: Option<String>,
        reason: Option<String>,
    },
    Signal {
        device_name: String,
        width: u32,
        height: u32,
        fps: f64,
        pixel_format: String,
    },
    Error(String),
}

impl VideoSignal {
    pub fn has_signal(&self) -> bool {
        matches!(self, Self::Signal { .. })
    }

    pub fn short_tag(&self) -> String {
        match self {
            Self::NoDevice => tr::video_no_card().to_string(),
            Self::NoSignal { .. } => tr::video_no_signal().to_string(),
            Self::Signal { device_name, .. } => tr::video_signal(device_name),
            Self::Error(_) => tr::video_fault().to_string(),
        }
    }
}

/// Host control link dimension — kept strictly separate from VideoSignal per UI design spec §5.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostLink {
    Disconnected,
    Connecting,
    Connected {
        quality: super::link::LinkQuality,
        transport: TransportKind,
    },
    Error(String),
}

impl HostLink {
    pub fn is_connected(&self) -> bool {
        matches!(self, Self::Connected { .. })
    }

    pub fn is_connecting(&self) -> bool {
        matches!(self, Self::Connecting)
    }

    pub fn short_tag(&self) -> String {
        match self {
            Self::Disconnected => tr::host_not_connected().to_string(),
            Self::Connecting => tr::host_connecting().to_string(),
            Self::Connected { transport, .. } => {
                tr::host_connected_by(transport.label())
            }
            Self::Error(_) => tr::host_connect_failed().to_string(),
        }
    }

    pub fn device_status(&self) -> DeviceStatus {
        match self {
            Self::Connected { .. } => DeviceStatus::Online,
            Self::Connecting => DeviceStatus::Connecting,
            Self::Disconnected | Self::Error(_) => DeviceStatus::Offline,
        }
    }
}

/// Control state dimension per UI design spec §5.
/// Invariant: `Controlling` is only active when `VideoSignal::Signal && HostLink::Connected`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControlState {
    ViewOnly,
    Controlling,
    Paused,
}

impl ControlState {
    pub fn effective(
        desired: Self,
        video_has_signal: bool,
        host_connected: bool,
        host_control_enabled: bool,
    ) -> Self {
        match desired {
            Self::ViewOnly => Self::ViewOnly,
            Self::Paused => Self::Paused,
            Self::Controlling => {
                if video_has_signal && host_connected && host_control_enabled {
                    Self::Controlling
                } else {
                    Self::Paused
                }
            }
        }
    }
}

/// Clipboard sync state per UI design spec §5.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClipboardSyncState {
    Off,
    On { last_synced_at: Option<Instant> },
}

impl ClipboardSyncState {
    pub fn is_on(&self) -> bool {
        matches!(self, Self::On { .. })
    }
}

/// Picture scale mode in the session HUD (UI design spec §8).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScaleMode {
    FitWindow,
    Original1to1,
}

/// Local cursor presentation strategy (Plan 1 `.remoteOnly` + Plan 2 `.localSynced` reservation).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CursorMode {
    /// Plan 1: hide local cursor inside active `videoDisplayRect` while controlling,
    /// because the Host cursor is composited into the streamed frame.
    RemoteOnly,
    /// Plan 2: the Host suppresses its cursor in the streamed frame, so the
    /// local cursor is the only cursor and must never be hidden. Host cursor
    /// shape sync is reserved; the system cursor is shown where shape sync
    /// is not supported.
    LocalSynced,
}

/// Cursor mode to request when starting or rebuilding the network video
/// stream. `game` is the classifier's effective mode and `relative` is the
/// raw relative-mouse toggle: either one keeps the Host cursor, because
/// classification alone can report Office or Media while relative input
/// is on. Only a controlling stream whose Host still grants control may
/// suppress the Host cursor, because a viewer (or a paused/reassigned
/// controller) sends no pointer positions and would otherwise see no
/// cursor. `host_supports_local_synced` is the negotiated
/// `Capabilities::local_synced_cursor` flag.
pub fn desired_stream_cursor_mode(
    game: bool,
    relative: bool,
    desired: ControlState,
    host_control_enabled: bool,
    host_supports_local_synced: bool,
) -> StreamCursorMode {
    StreamCursorMode::default_for(
        game || relative,
        desired == ControlState::Controlling && host_control_enabled,
        host_supports_local_synced,
    )
}

impl From<StreamCursorMode> for CursorMode {
    fn from(mode: StreamCursorMode) -> Self {
        match mode {
            StreamCursorMode::RemoteOnly => Self::RemoteOnly,
            StreamCursorMode::LocalSynced => Self::LocalSynced,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocalCursorAppearance {
    SystemDefault,
    Hidden,
}

/// Deterministic state machine ensuring the local macOS cursor is NEVER stuck invisible.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CursorPresentationState {
    pub mode: CursorMode,
    pub hide_local_cursor_enabled: bool,
    pub host_connected: bool,
    pub control_active: bool,
    pub window_focused: bool,
    pub pointer_in_video_rect: bool,
    pub pointer_over_hud: bool,
    /// Incremented only when the confirmed pointer state actually changes.
    /// Ordinary moves inside the video rect and the same physical move
    /// bubbling through both the root and canvas handlers do not bump it,
    /// so a native restore can tell whether a confirmed exit or re-entry
    /// was dispatched after the hide it restores.
    pub pointer_epoch: u64,
}

impl Default for CursorPresentationState {
    fn default() -> Self {
        Self {
            mode: CursorMode::RemoteOnly,
            hide_local_cursor_enabled: true,
            host_connected: false,
            control_active: false,
            window_focused: false,
            pointer_in_video_rect: false,
            pointer_over_hud: false,
            pointer_epoch: 0,
        }
    }
}

impl CursorPresentationState {
    pub fn appearance(&self) -> LocalCursorAppearance {
        if !self.host_connected
            || !self.control_active
            || !self.window_focused
            || !self.pointer_in_video_rect
            || self.pointer_over_hud
        {
            return LocalCursorAppearance::SystemDefault;
        }
        match self.mode {
            CursorMode::RemoteOnly => {
                if self.hide_local_cursor_enabled {
                    LocalCursorAppearance::Hidden
                } else {
                    LocalCursorAppearance::SystemDefault
                }
            }
            // The Host cursor is suppressed in the frame, so hiding the
            // local cursor here would leave no cursor at all. The debug
            // hide toggle only applies to RemoteOnly.
            CursorMode::LocalSynced => LocalCursorAppearance::SystemDefault,
        }
    }

    /// The pointer left the video rect, the canvas, or the window. Idempotent:
    /// repeated exits (canvas exit, window exit, focus loss) must never leave
    /// a stale `pointer_in_video_rect` that keeps the local cursor hidden.
    pub fn clear_pointer(&mut self) {
        if self.pointer_in_video_rect || self.pointer_over_hud {
            self.pointer_in_video_rect = false;
            self.pointer_over_hud = false;
            self.pointer_epoch = self.pointer_epoch.saturating_add(1);
        }
    }

    /// Record a confirmed pointer position from a GPUI move. The epoch
    /// moves only on a state change, so duplicate dispatches of one
    /// physical move and ordinary in-video moves do not look like a
    /// re-entry to a late native restore.
    pub fn record_pointer_update(&mut self, in_video_rect: bool, over_hud: bool) {
        if in_video_rect != self.pointer_in_video_rect || over_hud != self.pointer_over_hud {
            self.pointer_in_video_rect = in_video_rect;
            self.pointer_over_hud = over_hud;
            self.pointer_epoch = self.pointer_epoch.saturating_add(1);
        }
    }

    /// The native (Swift) fallback restored the system cursor because the
    /// pointer left the key window, without a GPUI exit or focus change.
    /// Stale generations are ignored. For the current generation, invalidate
    /// the cached native hide state; clear the stale pointer position only
    /// when no confirmed state change arrived since the hide (the exit was
    /// outside the window and GPUI never saw it). If a confirmed exit or
    /// re-entry was dispatched in between, the current pointer state is
    /// authoritative and the sync re-hides exactly once.
    pub fn on_native_restore_outside_window(
        &mut self,
        generation: u64,
        tracker: &mut CursorVisibilityTracker,
    ) {
        if generation != tracker.generation() {
            return;
        }
        tracker.note_unhidden();
        if self.pointer_epoch == tracker.epoch_at_hide() {
            self.clear_pointer();
        }
    }

    /// Session ended, disconnected, or the window closed. Clears every gating
    /// flag so `appearance()` can only return `SystemDefault`, while keeping
    /// the negotiated mode and the user's hide toggle for the next session.
    pub fn reset_for_session_end(&mut self) {
        self.window_focused = false;
        self.host_connected = false;
        self.control_active = false;
        self.clear_pointer();
    }
}

/// Edge-triggered hide/unhide state for the native cursor bridge.
///
/// The bridge is stateful (a transparent cursor plus a re-asserting event
/// monitor), so sending `hide` twice or dropping an `unhide` desynchronises
/// it from Rust. `update` therefore returns a bridge call only on an actual
/// change, and `force` re-sends the current state after the native side may
/// have restored the cursor out of band (resign key / app deactivate).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CursorVisibilityTracker {
    last_hidden: bool,
    owner_changed: bool,
    /// Incremented on every hide transition or handoff. Rust assigns it,
    /// passes it to the native side, and the native fallback echoes it back
    /// so stale restores can be recognised.
    generation: u64,
    /// Pointer epoch at which the current generation's hide was sent.
    epoch_at_hide: u64,
}

impl CursorVisibilityTracker {
    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn owns_hide(&self, generation: u64) -> bool {
        self.last_hidden && self.generation == generation
    }

    /// A direct handoff must supersede restores from the previous window
    /// without flashing the arrow between two hidden pictures.
    pub fn change_owner(&mut self) {
        self.owner_changed = true;
    }

    pub fn epoch_at_hide(&self) -> u64 {
        self.epoch_at_hide
    }

    fn apply_hide(&mut self, epoch: u64) {
        self.last_hidden = true;
        self.generation = self.generation.saturating_add(1);
        self.epoch_at_hide = epoch;
    }

    /// Returns `Some((hidden, generation))` only when the desired state changed.
    pub fn update(&mut self, hidden: bool, epoch: u64) -> Option<(bool, u64)> {
        let handoff = std::mem::take(&mut self.owner_changed);
        if hidden == self.last_hidden && !(hidden && handoff) {
            return None;
        }
        if hidden {
            self.apply_hide(epoch);
        } else {
            self.last_hidden = false;
        }
        Some((hidden, self.generation))
    }

    /// Re-send the desired state unconditionally and record it, converging
    /// with a native side that restored the cursor without Rust's knowledge.
    /// A visible-to-hidden force starts a new generation; re-asserting an
    /// already-hidden state keeps the current one.
    pub fn force(&mut self, hidden: bool, epoch: u64) -> (bool, u64) {
        let handoff = std::mem::take(&mut self.owner_changed);
        if hidden && (!self.last_hidden || handoff) {
            self.apply_hide(epoch);
        } else {
            self.last_hidden = hidden;
        }
        (hidden, self.generation)
    }

    /// Record an explicit native unhide sent outside `update` (session end).
    pub fn note_unhidden(&mut self) {
        self.last_hidden = false;
    }
}

/// Fullscreen chrome state machine (mirrors DeskPaneCore.WindowChromeState).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct FullscreenChromeState {
    pub is_fullscreen: bool,
    pub controls_visible_in_fullscreen: bool,
}

impl FullscreenChromeState {
    pub fn titlebar_visible(&self) -> bool {
        !self.is_fullscreen || self.controls_visible_in_fullscreen
    }

    pub fn on_enter_fullscreen(&mut self) {
        self.is_fullscreen = true;
        self.controls_visible_in_fullscreen = false;
    }

    pub fn on_exit_fullscreen(&mut self) {
        self.is_fullscreen = false;
        self.controls_visible_in_fullscreen = false;
    }

    pub fn toggle_fullscreen_controls(&mut self) {
        if self.is_fullscreen {
            self.controls_visible_in_fullscreen = !self.controls_visible_in_fullscreen;
        }
    }
}

/// Side-effect command emitted by `SessionLifecycle` transitions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionCommand {
    /// Initiate a Host connection for the given paired host ID.
    ConnectHost(String),
    /// Cleanly disconnect the active Host session and release remote input/cursor hooks.
    DisconnectHost { reason: &'static str },
    /// Prompt the user to pair a Windows Host before entering desktop control.
    PromptPairing,
}

/// Pure, deterministic state machine binding Host connection lifecycle strictly to
/// the Remote Desktop Session lifecycle:
/// - App launch / main window standby: never auto-connects.
/// - Enter Desktop (`Controlling`): auto-connects selected paired Host (or prompts pairing).
/// - View Only (`ViewOnly`): watches capture card without forcing Host connection;
///   upgrading to `Controlling` inside the session auto-connects Host on demand.
/// - Exit Desktop (return to main window / close session window / quit): cleanly disconnects Host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionLifecycle {
    pub session_open: bool,
    pub host_link: HostLink,
    pub active_host_id: Option<String>,
    pub desired_control_state: ControlState,
    pub(crate) automatic_attempts: usize,
    /// The Host may not know yet that the last connection is gone.
    pub(crate) wait_for_host: bool,
}

impl Default for SessionLifecycle {
    fn default() -> Self {
        Self::new()
    }
}

impl SessionLifecycle {
    pub fn new() -> Self {
        Self {
            session_open: false,
            host_link: HostLink::Disconnected,
            active_host_id: None,
            desired_control_state: ControlState::ViewOnly,
            automatic_attempts: 0,
            wait_for_host: false,
        }
    }

    pub fn is_host_connected_for(&self, host_id: &str) -> bool {
        self.host_link.is_connected() && self.active_host_id.as_deref() == Some(host_id)
    }

    pub fn is_host_connecting_for(&self, host_id: &str) -> bool {
        self.host_link.is_connecting() && self.active_host_id.as_deref() == Some(host_id)
    }

    pub fn is_host_error_for(&self, host_id: &str) -> bool {
        matches!(self.host_link, HostLink::Error(_))
            && self.active_host_id.as_deref() == Some(host_id)
    }

    pub fn host_link_for(&self, host_id: Option<&str>) -> HostLink {
        if host_id.is_some() && self.active_host_id.as_deref() == host_id {
            self.host_link.clone()
        } else {
            HostLink::Disconnected
        }
    }

    /// Pairing a new Host in standby never preemptively establishes a long-lived session.
    pub fn on_host_paired(&mut self, _host_id: &str) -> Option<SessionCommand> {
        None
    }

    /// User clicked the button that enters the desktop. Requires a paired Host and auto-connects it.
    pub fn enter_desktop(&mut self, selected_host_id: Option<&str>) -> Option<SessionCommand> {
        let Some(host_id) = selected_host_id else {
            return Some(SessionCommand::PromptPairing);
        };
        self.session_open = true;
        self.desired_control_state = ControlState::Controlling;
        if self.is_host_connected_for(host_id) || self.is_host_connecting_for(host_id) {
            return None;
        }
        self.active_host_id = Some(host_id.to_string());
        self.host_link = HostLink::Connecting;
        Some(SessionCommand::ConnectHost(host_id.to_string()))
    }

    /// User clicked the view-only button. Opens capture-card viewing without forcing a Host connection.
    pub fn enter_view_only(&mut self) -> Option<SessionCommand> {
        self.enter_view_only_with_host(None, false)
    }

    /// Opens a ViewOnly session; when `connect_host` is true (e.g. user selected iroh network
    /// video in standby), initiates the Host connection so network video/audio can stream while
    /// keeping keyboard/mouse control disabled (`ViewOnly`).
    pub fn enter_view_only_with_host(
        &mut self,
        selected_host_id: Option<&str>,
        connect_host: bool,
    ) -> Option<SessionCommand> {
        self.session_open = true;
        self.desired_control_state = ControlState::ViewOnly;
        if connect_host {
            return self.connect_in_open_session(selected_host_id);
        }
        None
    }

    /// Initiates a Host connection inside an already-open session without changing `desired_control_state`
    /// (used when switching from local capture card to iroh network video while in ViewOnly).
    pub fn connect_in_open_session(
        &mut self,
        selected_host_id: Option<&str>,
    ) -> Option<SessionCommand> {
        if !self.session_open {
            return None;
        }
        let host_id = selected_host_id?;
        if self.is_host_connected_for(host_id) || self.is_host_connecting_for(host_id) {
            return None;
        }
        self.active_host_id = Some(host_id.to_string());
        self.host_link = HostLink::Connecting;
        Some(SessionCommand::ConnectHost(host_id.to_string()))
    }

    /// User toggled control state inside a session.
    /// Enabling `Controlling` inside a `ViewOnly` session auto-connects the selected Host on demand.
    pub fn set_control_state(
        &mut self,
        desired: ControlState,
        selected_host_id: Option<&str>,
    ) -> Option<SessionCommand> {
        match desired {
            ControlState::Controlling => {
                let Some(host_id) = selected_host_id else {
                    self.desired_control_state = ControlState::ViewOnly;
                    return Some(SessionCommand::PromptPairing);
                };
                self.desired_control_state = ControlState::Controlling;
                if self.session_open
                    && !self.is_host_connected_for(host_id)
                    && !self.is_host_connecting_for(host_id)
                {
                    self.active_host_id = Some(host_id.to_string());
                    self.host_link = HostLink::Connecting;
                    return Some(SessionCommand::ConnectHost(host_id.to_string()));
                }
                None
            }
            ControlState::ViewOnly | ControlState::Paused => {
                self.desired_control_state = desired;
                None
            }
        }
    }

    /// User explicitly clicked retry inside an open session after a connection failure.
    pub fn retry_connect(&mut self, selected_host_id: Option<&str>) -> Option<SessionCommand> {
        if !self.session_open {
            return None;
        }
        let host_id = selected_host_id?;
        self.active_host_id = Some(host_id.to_string());
        self.host_link = HostLink::Connecting;
        Some(SessionCommand::ConnectHost(host_id.to_string()))
    }

    /// User exited desktop (returned to main window, closed session window, or quit app).
    /// Idempotently resets session state and commands a clean Host disconnect if needed.
    pub fn exit_session(&mut self, reason: &'static str) -> Option<SessionCommand> {
        let had_link = self.active_host_id.is_some()
            || !matches!(self.host_link, HostLink::Disconnected);
        self.session_open = false;
        self.desired_control_state = ControlState::ViewOnly;
        self.host_link = HostLink::Disconnected;
        self.active_host_id = None;
        if had_link {
            Some(SessionCommand::DisconnectHost { reason })
        } else {
            None
        }
    }

    /// Handles an asynchronous `HostClientEvent::Connecting` notification.
    /// Ignored if the session was already closed while connecting.
    pub fn on_host_connecting(&mut self, host_id: &str) -> bool {
        if !self.session_open {
            return false;
        }
        self.active_host_id = Some(host_id.to_string());
        self.host_link = HostLink::Connecting;
        true
    }

    /// Handles an asynchronous `HostClientEvent::Connected` notification.
    /// If the user already exited desktop before the handshake finished, requests an immediate disconnect.
    pub fn on_host_connected(
        &mut self,
        host_id: &str,
        transport: TransportKind,
    ) -> Option<SessionCommand> {
        if !self.session_open {
            self.host_link = HostLink::Disconnected;
            self.active_host_id = None;
            return Some(SessionCommand::DisconnectHost {
                reason: "stale_connect_after_exit",
            });
        }
        self.active_host_id = Some(host_id.to_string());
        self.automatic_attempts = 0;
        self.host_link = HostLink::Connected {
            quality: Default::default(),
            transport,
        };
        None
    }

    /// Handles an unexpected disconnect or connection error.
    /// Returns `true` if the session is still open and should surface the error to the user.
    pub fn on_host_disconnected(&mut self, reason: String) -> bool {
        if !self.session_open {
            self.host_link = HostLink::Disconnected;
            self.active_host_id = None;
            return false;
        }
        self.host_link = HostLink::Error(reason);
        true
    }

    const RETRY_SECONDS: [u64; 4] = [4, 8, 16, 32];
    const REFUSED: usize = usize::MAX;

    pub(crate) fn begin_dial(&mut self, explicit: bool) {
        self.wait_for_host = false;
        self.automatic_attempts = if explicit { 0 } else { self.automatic_attempts.saturating_add(1) };
    }

    /// False for an automatic reconnect.
    pub(crate) fn asked_by_user(&self) -> bool {
        self.automatic_attempts == 0
    }

    /// The next automatic dial comes after a second. Later ones start again
    /// with the first of the usual delays.
    pub(crate) fn wait_for_host(&mut self) {
        self.wait_for_host = true;
        self.automatic_attempts = 0;
    }

    pub(crate) fn retry_delay(&self) -> Option<u64> {
        if self.wait_for_host {
            return Some(1);
        }
        Self::RETRY_SECONDS.get(self.automatic_attempts).copied()
    }

    pub(crate) fn on_host_error(&mut self, fatal: bool) {
        // Any Error in place of Welcome ends the handshake, even from
        // an older Host that did not set the fatal flag.
        if fatal || self.host_link.is_connecting() {
            self.automatic_attempts = Self::REFUSED;
        }
    }

    /// Auto-reconnect only applies inside an open session that wants Control and hit a link error.
    pub fn should_auto_reconnect(&self, auto_reconnect_enabled: bool) -> bool {
        self.reconnect_delay(auto_reconnect_enabled, false).is_some()
    }

    pub(crate) fn reconnect_delay(&self, enabled: bool, restarting: bool) -> Option<u64> {
        if !self.session_open
            || !matches!(self.host_link, HostLink::Error(_))
            || self.automatic_attempts == Self::REFUSED
        {
            return None;
        }
        // During the bounded restart window the old service or application
        // may return only after the replacement exhausts its health deadline.
        // A provisional Host without a display can only be viewed. Keep
        // verifying the installation without re-enabling input.
        if restarting && self.desired_control_state != ControlState::Paused {
            Some(4)
        } else if enabled && self.desired_control_state == ControlState::Controlling {
            self.retry_delay()
        } else {
            None
        }
    }
}

/// Resolves which display should be active upon connecting to a Host, honoring any locally saved
/// `selected_display_id` if present in the Host's current display list.
///
/// Returns `(effective_display_id, display_id_to_send_to_host)`.
pub fn resolve_display_selection_on_connect(
    saved_display_id: Option<&str>,
    welcome_selected_id: Option<&str>,
    displays: &[DisplayInfo],
) -> (Option<String>, Option<String>) {
    if let Some(saved) = saved_display_id {
        if displays.iter().any(|d| d.id == saved) {
            let needs_send = welcome_selected_id != Some(saved);
            return (
                Some(saved.to_string()),
                if needs_send {
                    Some(saved.to_string())
                } else {
                    None
                },
            );
        }
    }
    let fallback = welcome_selected_id
        .map(ToString::to_string)
        .or_else(|| displays.first().map(|d| d.id.clone()));
    (fallback, None)
}

/// User's selected video source preference, persisted independently from live connection
/// and capture-card hotplug state so a manual choice is never silently overwritten.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum VideoSourcePreference {
    /// Automatic default: prefer external capture card when connected, otherwise
    /// auto-use iroh network video on connect.
    #[default]
    Auto,
    /// Explicitly selected iroh network video (+ 5ms network audio).
    /// Even when a USB capture card (e.g. LCC5046B) is attached, entering desktop
    /// always starts iroh 4K60 video + negotiated audio and never falls back to capture card.
    NetworkIroh,
    /// Explicitly selected local video capture device (AVFoundation uniqueID or test pattern).
    LocalDevice { device_id: String },
}

/// Describes whether iroh network video can currently be selected in the UI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NetworkVideoAvailability {
    /// Selected Host is currently connected via iroh and supports network video streaming.
    ReadyConnected { host_name: String },
    /// Selected paired Host uses iroh transport; selecting Network Video arms it for
    /// automatic start upon entering desktop / connecting (entering the desktop connects automatically).
    ReadyOnConnect { host_name: String },
    /// Network video cannot be used right now, with an actionable Chinese reason.
    Unavailable { reason: String },
}

impl NetworkVideoAvailability {
    pub fn is_selectable(&self) -> bool {
        matches!(self, Self::ReadyConnected { .. } | Self::ReadyOnConnect { .. })
    }

    pub fn is_connected_ready(&self) -> bool {
        matches!(self, Self::ReadyConnected { .. })
    }

    pub fn unavailable_reason(&self) -> Option<&str> {
        match self {
            Self::Unavailable { reason } => Some(reason.as_str()),
            _ => None,
        }
    }
}

pub fn resolve_network_video_availability(
    selected_host_name: Option<&str>,
    selected_host_transport: Option<TransportKind>,
    selected_host_link: &HostLink,
    host_supports_video_stream: bool,
) -> NetworkVideoAvailability {
    let Some(host_name) = selected_host_name else {
        return NetworkVideoAvailability::Unavailable {
            reason: tr::pair_host_first().to_string(),
        };
    };
    let transport = selected_host_transport.unwrap_or(TransportKind::Lan);
    if transport != TransportKind::Iroh {
        return NetworkVideoAvailability::Unavailable {
            reason: tr::network_video_needs_repair().to_string(),
        };
    }
    if matches!(
        selected_host_link,
        HostLink::Connected {
            transport: TransportKind::Iroh,
            ..
        }
    ) {
        if host_supports_video_stream {
            NetworkVideoAvailability::ReadyConnected {
                host_name: host_name.to_string(),
            }
        } else {
            NetworkVideoAvailability::Unavailable {
                reason: tr::network_video_not_enabled().to_string(),
            }
        }
    } else {
        NetworkVideoAvailability::ReadyOnConnect {
            host_name: host_name.to_string(),
        }
    }
}

/// Decides whether connecting to a video-capable `iroh` Host should automatically start
/// LAN/iroh network video streaming (+ network audio).
pub fn should_auto_select_network_video(
    preference: &VideoSourcePreference,
    source_override: Option<&str>,
    external_capture_card_count: usize,
    already_network_active: bool,
) -> bool {
    if already_network_active {
        return false;
    }
    match source_override {
        Some("network" | "iroh") => return true,
        Some("test" | "test4k" | "capture" | "card") => return false,
        _ => {}
    }
    match preference {
        VideoSourcePreference::NetworkIroh => true,
        VideoSourcePreference::LocalDevice { .. } => false,
        VideoSourcePreference::Auto => external_capture_card_count == 0,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NetworkSelectAction {
    /// Host is already connected via iroh and supports streaming — start video (+ audio) now.
    StartStreamNow { start_audio: bool },
    /// Host is paired via iroh but not connected yet — pause local capture preview & arm network video.
    /// When `connect_host` is true (e.g. inside an open ViewOnly session), initiate Host connection.
    ArmStandby { connect_host: bool },
    /// Selection rejected because no iroh-capable Host is available.
    Rejected { reason: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LocalSelectAction {
    ActivateLocal {
        device_id: String,
        stop_network_stream: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostConnectedVideoAction {
    StartNetworkStream { start_audio: bool },
    WarnHostUnsupported,
    KeepLocal,
}

/// Deterministic state machine governing Capture Card <-> iroh Network Video switching,
/// standby arming, hotplug resilience, and reconnect persistence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoSourceRouter {
    pub preference: VideoSourcePreference,
    pub source_override: Option<String>,
    pub active_video_device_id: Option<String>,
    pub network_video_active: bool,
    pub network_audio_active: bool,
}

impl VideoSourceRouter {
    /// Initializes video source selection from persisted preference, CLI override,
    /// paired Host transport, and discovered local devices `(id, is_external, is_test_pattern)`.
    pub fn new(
        saved_preference: VideoSourcePreference,
        source_override: Option<String>,
        selected_host_is_iroh: bool,
        devices: &[(&str, bool, bool)],
    ) -> Self {
        let pick_external_or_first = || -> Option<String> {
            devices
                .iter()
                .find(|(_, is_ext, _)| *is_ext)
                .or_else(|| devices.first())
                .map(|(id, _, _)| (*id).to_string())
        };
        let pick_test_or_first = || -> Option<String> {
            devices
                .iter()
                .find(|(_, _, is_test)| *is_test)
                .or_else(|| devices.first())
                .map(|(id, _, _)| (*id).to_string())
        };

        let (preference, active_video_device_id) = match source_override.as_deref() {
            Some("network" | "iroh") => (
                VideoSourcePreference::NetworkIroh,
                Some(NETWORK_VIDEO_DEVICE_ID.to_string()),
            ),
            Some("test" | "test4k") => (VideoSourcePreference::Auto, pick_test_or_first()),
            Some("capture" | "card") => (VideoSourcePreference::Auto, pick_external_or_first()),
            _ => match &saved_preference {
                VideoSourcePreference::NetworkIroh if selected_host_is_iroh => (
                    VideoSourcePreference::NetworkIroh,
                    Some(NETWORK_VIDEO_DEVICE_ID.to_string()),
                ),
                VideoSourcePreference::NetworkIroh => {
                    // Persisted NetworkIroh, but no iroh Host is currently selected; stay safe on local preview.
                    (VideoSourcePreference::Auto, pick_external_or_first())
                }
                VideoSourcePreference::LocalDevice { device_id } => {
                    if devices.iter().any(|(id, _, _)| id == &device_id.as_str()) {
                        (saved_preference.clone(), Some(device_id.clone()))
                    } else {
                        (saved_preference.clone(), None)
                    }
                }
                VideoSourcePreference::Auto => (VideoSourcePreference::Auto, pick_external_or_first()),
            },
        };

        Self {
            preference,
            source_override,
            active_video_device_id,
            network_video_active: false,
            network_audio_active: false,
        }
    }

    /// True whenever iroh network video is either actively streaming OR explicitly armed for the
    /// currently selected iroh Host (pre-connection standby or connecting).
    pub fn is_network_selected(&self, availability: &NetworkVideoAvailability) -> bool {
        self.network_video_active
            || (self.preference == VideoSourcePreference::NetworkIroh
                && availability.is_selectable())
    }

    /// True when the user explicitly armed iroh network video in standby / before stream startup.
    pub fn is_armed_network_standby(&self, availability: &NetworkVideoAvailability) -> bool {
        !self.network_video_active
            && self.preference == VideoSourcePreference::NetworkIroh
            && availability.is_selectable()
    }

    pub fn select_network_video(
        &mut self,
        availability: &NetworkVideoAvailability,
        session_open: bool,
        host_connecting: bool,
        host_supports_audio: bool,
    ) -> NetworkSelectAction {
        match availability {
            NetworkVideoAvailability::Unavailable { reason } => NetworkSelectAction::Rejected {
                reason: reason.clone(),
            },
            NetworkVideoAvailability::ReadyConnected { .. } => {
                self.preference = VideoSourcePreference::NetworkIroh;
                self.source_override = None;
                self.network_video_active = true;
                self.active_video_device_id = Some(NETWORK_VIDEO_DEVICE_ID.to_string());
                NetworkSelectAction::StartStreamNow {
                    start_audio: host_supports_audio && !self.network_audio_active,
                }
            }
            NetworkVideoAvailability::ReadyOnConnect { .. } => {
                self.preference = VideoSourcePreference::NetworkIroh;
                self.source_override = None;
                self.network_video_active = false;
                self.network_audio_active = false;
                self.active_video_device_id = Some(NETWORK_VIDEO_DEVICE_ID.to_string());
                NetworkSelectAction::ArmStandby {
                    connect_host: session_open && !host_connecting,
                }
            }
        }
    }

    pub fn select_local_device(&mut self, device_id: &str) -> LocalSelectAction {
        let stop_network_stream = self.network_video_active || self.network_audio_active;
        self.preference = VideoSourcePreference::LocalDevice {
            device_id: device_id.to_string(),
        };
        self.source_override = None;
        self.network_video_active = false;
        self.network_audio_active = false;
        self.active_video_device_id = Some(device_id.to_string());
        LocalSelectAction::ActivateLocal {
            device_id: device_id.to_string(),
            stop_network_stream,
        }
    }

    pub fn on_host_connected(
        &mut self,
        transport: TransportKind,
        host_supports_video: bool,
        host_supports_audio: bool,
        external_capture_card_count: usize,
    ) -> HostConnectedVideoAction {
        if self.network_video_active {
            return HostConnectedVideoAction::KeepLocal;
        }
        let wants_network = should_auto_select_network_video(
            &self.preference,
            self.source_override.as_deref(),
            external_capture_card_count,
            false,
        );
        if !wants_network {
            return HostConnectedVideoAction::KeepLocal;
        }
        if transport == TransportKind::Iroh && host_supports_video {
            self.network_video_active = true;
            self.active_video_device_id = Some(NETWORK_VIDEO_DEVICE_ID.to_string());
            HostConnectedVideoAction::StartNetworkStream {
                start_audio: host_supports_audio && !self.network_audio_active,
            }
        } else if self.preference == VideoSourcePreference::NetworkIroh {
            HostConnectedVideoAction::WarnHostUnsupported
        } else {
            HostConnectedVideoAction::KeepLocal
        }
    }

    /// Handles Host disconnect or session exit. Stops live network flags while preserving
    /// the user's explicit `VideoSourcePreference::NetworkIroh` choice for next session.
    /// Returns `(was_video_active, was_audio_active)`.
    pub fn on_host_disconnected(&mut self) -> (bool, bool) {
        let was_video = self.network_video_active;
        let was_audio = self.network_audio_active;
        self.network_video_active = false;
        self.network_audio_active = false;
        if self.preference == VideoSourcePreference::NetworkIroh {
            self.active_video_device_id = Some(NETWORK_VIDEO_DEVICE_ID.to_string());
        } else if self.active_video_device_id.as_deref() == Some(NETWORK_VIDEO_DEVICE_ID) {
            self.active_video_device_id = None;
        }
        (was_video, was_audio)
    }

    /// Reconciles local device hot-plug list updates without ever clobbering an active
    /// or standby-armed `NetworkIroh` selection.
    pub fn on_video_devices_updated(&mut self, device_ids: &[&str]) {
        if self.network_video_active || self.preference == VideoSourcePreference::NetworkIroh {
            return;
        }
        if let VideoSourcePreference::LocalDevice { device_id } = &self.preference {
            self.active_video_device_id = device_ids.contains(&device_id.as_str()).then(|| device_id.clone());
        } else if !self.active_video_device_id.as_deref().is_some_and(|id| device_ids.contains(&id)) {
            self.active_video_device_id = device_ids.first().map(|s| (*s).to_string());
        }
    }

    /// Returns true if an asynchronous bridge video signal/frame event from a local capture
    /// device should be ignored because NetworkIroh is currently armed or actively streaming.
    pub fn should_ignore_bridge_video_event(&self, snap_device_id: Option<&str>) -> bool {
        if self.network_video_active {
            return snap_device_id.is_some_and(|id| id != NETWORK_VIDEO_DEVICE_ID);
        }
        self.active_video_device_id.is_none()
            || self.active_video_device_id.as_deref() == Some(NETWORK_VIDEO_DEVICE_ID)
            || snap_device_id.is_some_and(|id| Some(id) != self.active_video_device_id.as_deref())
    }
}

#[cfg(test)]
mod cursor_tests {
    use super::*;

    fn hidden_eligible() -> CursorPresentationState {
        let mut cur = CursorPresentationState::default();
        cur.host_connected = true;
        cur.control_active = true;
        cur.window_focused = true;
        cur.pointer_in_video_rect = true;
        cur
    }

    #[test]
    fn fast_exit_and_reentry_never_leaves_a_stale_hidden_state() {
        let mut cur = hidden_eligible();
        assert_eq!(cur.appearance(), LocalCursorAppearance::Hidden);
        for _ in 0..3 {
            cur.clear_pointer();
            assert_eq!(cur.appearance(), LocalCursorAppearance::SystemDefault);
            cur.clear_pointer();
            assert_eq!(cur.appearance(), LocalCursorAppearance::SystemDefault);
            cur.pointer_in_video_rect = true;
            assert_eq!(cur.appearance(), LocalCursorAppearance::Hidden);
        }
    }

    #[test]
    fn focus_loss_and_disconnect_restore_the_cursor() {
        let mut cur = hidden_eligible();
        cur.window_focused = false;
        assert_eq!(cur.appearance(), LocalCursorAppearance::SystemDefault);
        cur.window_focused = true;
        cur.host_connected = false;
        assert_eq!(cur.appearance(), LocalCursorAppearance::SystemDefault);
        cur.host_connected = true;
        cur.reset_for_session_end();
        assert_eq!(cur.appearance(), LocalCursorAppearance::SystemDefault);
        assert!(!cur.window_focused && !cur.host_connected && !cur.control_active);
        assert!(!cur.pointer_in_video_rect && !cur.pointer_over_hud);
    }

    #[test]
    fn session_end_reset_preserves_mode_and_hide_toggle() {
        let mut cur = hidden_eligible();
        cur.mode = CursorMode::LocalSynced;
        cur.hide_local_cursor_enabled = false;
        cur.reset_for_session_end();
        assert_eq!(cur.mode, CursorMode::LocalSynced);
        assert!(!cur.hide_local_cursor_enabled);
    }

    #[test]
    fn local_synced_never_hides_even_inside_the_video_rect() {
        let mut cur = hidden_eligible();
        cur.mode = CursorMode::LocalSynced;
        assert_eq!(cur.appearance(), LocalCursorAppearance::SystemDefault);
    }

    fn sync(
        cur: &CursorPresentationState,
        tracker: &mut CursorVisibilityTracker,
    ) -> Option<(bool, u64)> {
        tracker.update(cur.appearance() == LocalCursorAppearance::Hidden, cur.pointer_epoch)
    }

    #[test]
    fn visibility_tracker_emits_hide_and_unhide_exactly_once() {
        let mut tracker = CursorVisibilityTracker::default();
        assert_eq!(tracker.update(false, 0), None);
        assert_eq!(tracker.update(true, 0), Some((true, 1)));
        assert_eq!(tracker.update(true, 0), None);
        assert_eq!(tracker.update(false, 0), Some((false, 1)));
        assert_eq!(tracker.update(false, 0), None);
        assert_eq!(tracker.update(true, 0), Some((true, 2)));
        assert_eq!(tracker.update(false, 0), Some((false, 2)));
        assert_eq!(tracker.update(false, 0), None);
    }

    #[test]
    fn native_restore_without_reentry_clears_stale_pointer() {
        // Hidden, then Swift restores with no confirmed GPUI state change
        // at all (exit outside the window, no re-entry): the stale
        // in-video position must be dropped, not re-hidden.
        let mut cur = hidden_eligible();
        cur.record_pointer_update(true, false);
        let mut tracker = CursorVisibilityTracker::default();
        assert_eq!(sync(&cur, &mut tracker), Some((true, 1)));
        cur.on_native_restore_outside_window(1, &mut tracker);
        assert!(cur.window_focused);
        assert!(!cur.pointer_in_video_rect);
        assert_eq!(cur.appearance(), LocalCursorAppearance::SystemDefault);
        assert_eq!(sync(&cur, &mut tracker), None);
        // A later genuine re-entry hides exactly once.
        cur.record_pointer_update(true, false);
        assert_eq!(sync(&cur, &mut tracker), Some((true, 2)));
        for _ in 0..3 {
            assert_eq!(sync(&cur, &mut tracker), None);
        }
    }

    #[test]
    fn duplicate_bubble_and_in_video_moves_do_not_look_like_reentry() {
        // One physical move dispatched through both the root and canvas
        // handlers, plus ordinary in-video moves, must not bump the epoch:
        // a restore for the current hide still clears the stale position.
        let mut cur = hidden_eligible();
        cur.pointer_in_video_rect = false;
        cur.record_pointer_update(true, false);
        cur.record_pointer_update(true, false);
        cur.record_pointer_update(true, false);
        assert_eq!(cur.pointer_epoch, 1);
        let mut tracker = CursorVisibilityTracker::default();
        assert_eq!(sync(&cur, &mut tracker), Some((true, 1)));
        cur.on_native_restore_outside_window(1, &mut tracker);
        assert!(!cur.pointer_in_video_rect);
        assert_eq!(sync(&cur, &mut tracker), None);
    }

    #[test]
    fn real_reentry_before_late_restore_preserves_new_position() {
        // Confirmed exit, then re-entry, then the restore notification for
        // the previous hide arrives late: the new position wins and the
        // next sync re-hides exactly once.
        let mut cur = hidden_eligible();
        cur.record_pointer_update(true, false);
        let mut tracker = CursorVisibilityTracker::default();
        assert_eq!(sync(&cur, &mut tracker), Some((true, 1)));
        cur.record_pointer_update(false, false);
        cur.record_pointer_update(true, false);
        cur.on_native_restore_outside_window(1, &mut tracker);
        assert!(cur.pointer_in_video_rect);
        assert_eq!(sync(&cur, &mut tracker), Some((true, 2)));
        for _ in 0..3 {
            assert_eq!(sync(&cur, &mut tracker), None);
        }
    }

    #[test]
    fn late_restore_after_new_hide_is_ignored() {
        // Exit, re-entry, and a fresh hide (generation 2) all happen before
        // the restore for generation 1 is delivered: it must not mark the
        // cursor visible or clear the new position.
        let mut cur = hidden_eligible();
        cur.record_pointer_update(true, false);
        let mut tracker = CursorVisibilityTracker::default();
        assert_eq!(sync(&cur, &mut tracker), Some((true, 1)));
        cur.record_pointer_update(false, false);
        assert_eq!(sync(&cur, &mut tracker), Some((false, 1)));
        cur.record_pointer_update(true, false);
        assert_eq!(sync(&cur, &mut tracker), Some((true, 2)));
        cur.on_native_restore_outside_window(1, &mut tracker);
        assert!(cur.pointer_in_video_rect);
        assert_eq!(sync(&cur, &mut tracker), None);
    }

    #[test]
    fn direct_reentry_consumed_before_recording_hides_once_without_motion() {
        // Swift restores synchronously; the pending boundary is consumed
        // before the re-entry move is recorded, and the pointer then
        // stops. No outside state was ever confirmed.
        let mut cur = hidden_eligible();
        cur.record_pointer_update(true, false);
        let mut tracker = CursorVisibilityTracker::default();
        assert_eq!(sync(&cur, &mut tracker), Some((true, 1)));
        cur.on_native_restore_outside_window(1, &mut tracker);
        cur.record_pointer_update(true, false);
        assert!(cur.pointer_in_video_rect);
        assert_eq!(sync(&cur, &mut tracker), Some((true, 2)));
        assert_eq!(sync(&cur, &mut tracker), None);
    }

    #[test]
    fn rejected_hide_outside_window_waits_for_real_video_hit() {
        // Rust sends a hide for a stale in-video position, but the pointer
        // is actually outside the key window. Swift rejects it without
        // installing monitors and reports the same generation back. Rust
        // must not re-hide until a real video hit, however long the
        // pointer stays outside (title bar, letterbox, other monitor).
        let mut cur = hidden_eligible();
        cur.record_pointer_update(true, false);
        let mut tracker = CursorVisibilityTracker::default();
        assert_eq!(sync(&cur, &mut tracker), Some((true, 1)));
        cur.on_native_restore_outside_window(1, &mut tracker);
        assert!(!cur.pointer_in_video_rect);
        assert_eq!(sync(&cur, &mut tracker), None);
        // Stale or wrong-generation reports change nothing.
        cur.on_native_restore_outside_window(1, &mut tracker);
        cur.on_native_restore_outside_window(99, &mut tracker);
        assert_eq!(sync(&cur, &mut tracker), None);
        // The first real video hit hides exactly once.
        cur.record_pointer_update(true, false);
        assert_eq!(sync(&cur, &mut tracker), Some((true, 2)));
        assert_eq!(sync(&cur, &mut tracker), None);
    }

    #[test]
    fn stale_restore_generation_is_ignored() {
        let mut cur = hidden_eligible();
        cur.record_pointer_update(true, false);
        let mut tracker = CursorVisibilityTracker::default();
        assert_eq!(sync(&cur, &mut tracker), Some((true, 1)));
        cur.on_native_restore_outside_window(0, &mut tracker);
        assert!(cur.pointer_in_video_rect);
        assert_eq!(sync(&cur, &mut tracker), None);
    }

    #[test]
    fn native_restore_outside_window_keeps_local_synced_visible() {
        let mut cur = hidden_eligible();
        cur.mode = CursorMode::LocalSynced;
        let mut tracker = CursorVisibilityTracker::default();
        assert_eq!(sync(&cur, &mut tracker), None);
        cur.on_native_restore_outside_window(0, &mut tracker);
        cur.record_pointer_update(true, false);
        assert_eq!(cur.appearance(), LocalCursorAppearance::SystemDefault);
        assert_eq!(sync(&cur, &mut tracker), None);
    }

    #[test]
    fn visibility_tracker_force_resyncs_after_out_of_band_restore() {
        let mut tracker = CursorVisibilityTracker::default();
        assert_eq!(tracker.update(true, 0), Some((true, 1)));
        assert_eq!(tracker.update(true, 0), None);
        assert_eq!(tracker.force(true, 0), (true, 1));
        assert_eq!(tracker.update(true, 0), None);
        assert_eq!(tracker.update(false, 0), Some((false, 1)));
        tracker.note_unhidden();
        assert_eq!(tracker.update(false, 0), None);
    }
}

#[cfg(test)]
mod reconnect_tests {
    use super::*;

    #[test]
    fn update_recovery_can_verify_a_view_only_desktop_without_requesting_control() {
        let mut session = SessionLifecycle::new();
        session.enter_desktop(Some("host"));
        session.on_host_connected("host", TransportKind::Lan);
        session.desired_control_state = ControlState::ViewOnly;
        session.on_host_disconnected("rollback".into());
        assert_eq!(session.reconnect_delay(false, true), Some(4));
        assert_eq!(session.reconnect_delay(true, false), None);
        assert_eq!(session.desired_control_state, ControlState::ViewOnly);
        session.set_control_state(ControlState::Paused, Some("host"));
        assert_eq!(session.reconnect_delay(true, true), None);
        session.exit_session("cancelled");
        assert_eq!(session.reconnect_delay(true, true), None);
    }

    #[test]
    fn an_open_window_stops_redialing_after_a_host_refusal() {
        for fatal in [true, false] {
            let mut session = SessionLifecycle::new();
            session.enter_desktop(Some("host"));
            session.on_host_connected("host", TransportKind::Lan);
            session.on_host_error(false);
            session.on_host_disconnected("link lost".into());
            assert_eq!(session.retry_delay(), Some(4));
            session.retry_connect(Some("host"));
            session.begin_dial(false);
            session.on_host_error(fatal);
            session.on_host_disconnected("setup required".into());
            for _ in 0..100 {
                assert!(!session.should_auto_reconnect(true));
                assert_eq!(session.reconnect_delay(false, true), None);
            }
            assert_eq!(session.host_link, HostLink::Error("setup required".into()));
            assert!(session.retry_connect(Some("host")).is_some());
            session.begin_dial(true);
            session.on_host_disconnected("offline".into());
            for seconds in [4, 8, 16, 32] {
                assert!(session.should_auto_reconnect(true));
                assert_eq!(session.retry_delay(), Some(seconds));
                session.begin_dial(false);
                session.on_host_disconnected("offline".into());
            }
            assert!(!session.should_auto_reconnect(true));
            assert_eq!(session.reconnect_delay(false, true), Some(4));
            assert_eq!(session.reconnect_delay(false, false), None);
            session.on_host_connected("host", TransportKind::Lan);
            session.on_host_disconnected("offline".into());
            assert_eq!(session.retry_delay(), Some(4));
        }
    }
}
