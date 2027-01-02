use base64::Engine as _;
use serde::{Deserialize, Serialize};

use crate::file_transfer::{
    validate_chunk, validate_file_clipboard_update, validate_manifest_entries,
    validate_relative_transfer_path, FileClipboardAck, FileClipboardFetch, FileClipboardUpdate,
    FileTransferAccept, FileTransferAck, FileTransferCancel, FileTransferChunk,
    FileTransferComplete, FileTransferConflictResolve, FileTransferDirListing,
    FileTransferListDirRequest, FileTransferManifest, FileTransferMkdirRequest,
    FileTransferMkdirResult, FileTransferStart, FileTransferWelcome,
};
use crate::input::{DisplayInfo, KeyCode, MouseButton};
use crate::remote_app::{
    validate_opaque_remote_id, validate_remote_app_resize, validate_remote_app_stream_id,
    AppCatalogWelcome, RemoteAppFocus, RemoteAppMove, RemoteAppQuit, RemoteAppQuitResult,
    RemoteAppResize, RemoteAppSnapshot, RemoteAppSnapshotRequest, RemoteAppStateUpdate,
    RemoteAppTarget, RemoteAppWelcome, RemoteAppsList, REMOTE_APP_MAX_CATALOG_ENTRIES,
    REMOTE_APP_MAX_SNAPSHOT_WINDOWS, REMOTE_APP_MAX_WINDOWS, REMOTE_APP_SNAPSHOT_MAX_HEIGHT,
    REMOTE_APP_SNAPSHOT_MAX_PNG_BYTES, REMOTE_APP_SNAPSHOT_MAX_WIDTH,
};
use crate::{
    MAX_CLIPBOARD_TEXT_BYTES, PROTOCOL_VERSION, TERMINAL_MAX_COLS, TERMINAL_MAX_INPUT_BYTES,
    TERMINAL_MAX_ROWS,
};

pub fn encode_terminal_bytes(bytes: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

pub fn decode_terminal_bytes(encoded: &str) -> Result<Vec<u8>, String> {
    base64::engine::general_purpose::STANDARD
        .decode(encoded.as_bytes())
        .map_err(|e| format!("invalid terminal base64 data: {e}"))
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WireMessage {
    pub version: u16,
    #[serde(flatten)]
    pub body: MessageBody,
}

impl WireMessage {
    pub fn v1(body: MessageBody) -> Self {
        Self {
            version: PROTOCOL_VERSION,
            body,
        }
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.version != PROTOCOL_VERSION {
            return Err(format!(
                "unsupported protocol version {} (expected {})",
                self.version, PROTOCOL_VERSION
            ));
        }

        match &self.body {
            MessageBody::RtcCandidate { candidate }
                if candidate.is_empty() || candidate.len() > 512 || candidate.contains(['\r', '\n']) => {
                    return Err("invalid RTC candidate".into());
                }
            MessageBody::RtcOffer { sdp } | MessageBody::RtcAnswer { sdp }
                if sdp.is_empty() || sdp.len() > 32 * 1024 => {
                    return Err("invalid RTC description size".into());
                }
            MessageBody::SetVideoPolicy(p)
            | MessageBody::StartStream(StartStream { policy: Some(p), .. }) if !p.valid() => {
                return Err("invalid video bitrate ceiling".into())
            }
            MessageBody::VideoTrace(rows) if rows.len() > 24 => {
                return Err("oversize video trace".into())
            }
            MessageBody::ClipboardUpdate(update) => {
                if update.text.len() > MAX_CLIPBOARD_TEXT_BYTES {
                    return Err(format!(
                        "clipboard text exceeds {} bytes (got {})",
                        MAX_CLIPBOARD_TEXT_BYTES,
                        update.text.len()
                    ));
                }
            }
            MessageBody::InputEvent(msg) => {
                if let InputEvent::MouseMoveAbs { x, y } = msg.event {
                    if !x.is_finite() || !y.is_finite() {
                        return Err("non-finite mouse coordinates".to_string());
                    }
                }
            }
            MessageBody::Hello(hello) => {
                match &hello.session {
                    Some(SessionRequest::Terminal { cols, rows, .. }) => {
                        validate_terminal_size(*cols, *rows)?;
                    }
                    Some(SessionRequest::RemoteApp { target, stream_id }) => {
                        target.validate()?;
                        if let Some(id) = stream_id {
                            validate_remote_app_stream_id(*id)?;
                        }
                    }
                    _ => {}
                }
            }
            MessageBody::RemoteAppResize(resize) => {
                validate_remote_app_stream_id(resize.stream_id)?;
                validate_remote_app_resize(resize.width, resize.height)?;
            }
            MessageBody::RemoteAppMove(mv) => {
                validate_remote_app_stream_id(mv.stream_id)?;
            }
            MessageBody::RemoteAppFocus(focus) => {
                validate_remote_app_stream_id(focus.stream_id)?;
            }
            MessageBody::RemoteAppQuit(quit) => {
                validate_remote_app_stream_id(quit.stream_id)?;
            }
            MessageBody::RemoteAppsList(list) => {
                if list.apps.len() > REMOTE_APP_MAX_CATALOG_ENTRIES {
                    return Err(format!(
                        "remote app catalog exceeds {} entries",
                        REMOTE_APP_MAX_CATALOG_ENTRIES
                    ));
                }
                if list.windows.len() > REMOTE_APP_MAX_WINDOWS {
                    return Err(format!(
                        "remote app window list exceeds {} entries",
                        REMOTE_APP_MAX_WINDOWS
                    ));
                }
            }
            MessageBody::CaptureRemoteAppSnapshots(req) => {
                if req.window_ids.len() > REMOTE_APP_MAX_SNAPSHOT_WINDOWS {
                    return Err(format!(
                        "remote app snapshot request exceeds {} windows",
                        REMOTE_APP_MAX_SNAPSHOT_WINDOWS
                    ));
                }
                for id in &req.window_ids {
                    validate_opaque_remote_id("window_id", id)?;
                }
            }
            MessageBody::RemoteAppSnapshot(snap) => {
                validate_opaque_remote_id("window_id", &snap.window_id)?;
                if let Some(image) = &snap.image {
                    image.validate_with_limits(
                        REMOTE_APP_SNAPSHOT_MAX_WIDTH,
                        REMOTE_APP_SNAPSHOT_MAX_HEIGHT,
                        REMOTE_APP_SNAPSHOT_MAX_PNG_BYTES,
                    )?;
                }
            }
            MessageBody::DesktopSnapshot(snap) => {
                if let Some(image) = &snap.image {
                    image.validate()?;
                }
            }
            MessageBody::Welcome(welcome) => {
                if let Some(cat) = welcome.app_catalog.as_deref() {
                    if cat.apps.len() > REMOTE_APP_MAX_CATALOG_ENTRIES {
                        return Err(format!(
                            "app catalog welcome exceeds {} entries",
                            REMOTE_APP_MAX_CATALOG_ENTRIES
                        ));
                    }
                    if cat.windows.len() > REMOTE_APP_MAX_WINDOWS {
                        return Err(format!(
                            "app catalog welcome exceeds {} windows",
                            REMOTE_APP_MAX_WINDOWS
                        ));
                    }
                }
            }
            MessageBody::TerminalInput(input) => {
                let bytes = decode_terminal_bytes(&input.data)?;
                if bytes.is_empty() || bytes.len() > TERMINAL_MAX_INPUT_BYTES {
                    return Err(format!(
                        "terminal input must contain 1..={TERMINAL_MAX_INPUT_BYTES} bytes"
                    ));
                }
            }
            MessageBody::TerminalResize(resize) => {
                validate_terminal_size(resize.cols, resize.rows)?;
            }
            MessageBody::VirtualDisplay(VirtualDisplayRequest { mode: Some(mode), .. }) => {
                mode.validate()?;
            }
            MessageBody::FileTransferMkdir(req) => {
                validate_relative_transfer_path(&req.name)?;
            }
            MessageBody::FileTransferStart(start) => {
                validate_manifest_entries(&start.entries)?;
            }
            MessageBody::FileTransferManifest(manifest) => {
                validate_manifest_entries(&manifest.entries)?;
            }
            MessageBody::FileTransferAccept(accept) => {
                for plan in &accept.resolved_entries {
                    validate_relative_transfer_path(&plan.resolved_relative_path)?;
                    if let Some(hash) = &plan.resume_prefix_sha256 {
                        crate::file_transfer::validate_sha256_hex(hash)?;
                    }
                }
            }
            MessageBody::FileTransferChunk(chunk) => {
                validate_chunk(chunk)?;
            }
            MessageBody::FileClipboardUpdate(update) => {
                validate_file_clipboard_update(update)?;
            }
            MessageBody::ClipboardImageOffer(offer) => {
                crate::clipboard_image::validate_clipboard_image_offer(offer)?;
            }
            _ => {}
        }

        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", content = "payload", rename_all = "snake_case")]
pub enum MessageBody {
    PairRequest(PairRequest),
    PairResponse(PairResponse),
    Hello(Hello),
    Welcome(Welcome),
    Ping(Ping),
    Pong(Pong),
    DisplayState(DisplayState),
    SelectDisplay(SelectDisplay),
    ControlState(ControlState),
    HostUpdate(HostUpdate),
    HostUpdateStatus(HostUpdateStatus),
    Gamepad(GamepadMessage),
    InputEvent(InputEventMessage),
    ReleaseAllInput(ReleaseAllInput),
    ClipboardToggle(ClipboardToggle),
    /// Host-wide permission change. The client echoes the generation on this
    /// stream before sending under the new permission. Only when negotiated.
    ClipboardPolicy { generation: u64 },
    ClipboardUpdate(ClipboardUpdate),
    ClipboardAck(ClipboardAck),
    StartStream(StartStream),
    SetCursorMode { stream_id: u16, cursor_mode: StreamCursorMode },
    SetVideoPolicy(VideoPolicy),
    StopStream(StopStream),
    RequestIdr(RequestIdr),
    VideoStreamStatus(VideoStreamStatus),
    VideoHealth(Box<VideoHealth>),
    VideoPresented(VideoPresented),
    /// Only inside the authenticated desktop stream, after webrtc_lan negotiation.
    RtcOffer { sdp: String },
    RtcAnswer { sdp: String },
    RtcCandidate { candidate: String },
    RtcStop { reason: String },
    VideoTrace(Vec<VideoTrace>),
    PcmAvailable(bool),
    SceneLock(Option<Scene>),
    SceneChanged(Scene),
    AppScene(AppScene),
    SetAppScene(AppScene),
    AudioCaptureMode(AudioCaptureMode),
    StartAudioStream(StartAudioStream),
    StopAudioStream(StopAudioStream),
    AudioStreamStatus(AudioStreamStatus),
    TerminalInput(TerminalInput),
    TerminalResize(TerminalResize),
    TerminalClose(TerminalClose),
    TerminalOutput(TerminalOutput),
    TerminalExit(TerminalExit),
    VirtualDisplay(VirtualDisplayRequest),
    VirtualDisplayStatus(VirtualDisplayStatus),
    FileTransferListDir(FileTransferListDirRequest),
    FileTransferDirListing(FileTransferDirListing),
    FileTransferMkdir(FileTransferMkdirRequest),
    FileTransferMkdirResult(FileTransferMkdirResult),
    FileTransferStart(FileTransferStart),
    FileTransferManifest(FileTransferManifest),
    FileTransferAccept(FileTransferAccept),
    FileTransferConflictResolve(FileTransferConflictResolve),
    FileTransferChunk(FileTransferChunk),
    FileTransferAck(FileTransferAck),
    FileTransferCancel(FileTransferCancel),
    FileTransferComplete(FileTransferComplete),
    /// Effective desktop permission after this many ControlState and
    /// ClipboardToggle frames on this stream. Only sent when negotiated.
    FileClipboardState { revision: u64, enabled: bool },
    FileClipboardUpdate(FileClipboardUpdate),
    FileClipboardAck(FileClipboardAck),
    FileClipboardFetch(FileClipboardFetch),
    /// Like `FileClipboardState`, for images. Only sent when negotiated.
    ClipboardImageState { revision: u64, enabled: bool },
    ClipboardImageOffer(crate::ClipboardImageOffer),
    ClipboardImageAck(crate::ClipboardImageAck),
    ListRemoteApps,
    RemoteAppsList(RemoteAppsList),
    CaptureRemoteAppSnapshots(RemoteAppSnapshotRequest),
    RemoteAppSnapshot(RemoteAppSnapshot),
    RemoteAppSnapshotsDone,
    RemoteAppState(RemoteAppStateUpdate),
    RemoteAppResize(RemoteAppResize),
    RemoteAppMove(RemoteAppMove),
    RemoteAppFocus(RemoteAppFocus),
    RemoteAppQuit(RemoteAppQuit),
    RemoteAppQuitResult(RemoteAppQuitResult),
    RemoteAppTakeover,
    DesktopSnapshot(DesktopSnapshot),
    SnapshotAllowed,
    /// The answer to a one-shot `SessionRequest::Power`. The Host sends it
    /// before acting, so an accepted request may still be followed by a
    /// disconnect that the client treats as expected.
    PowerResult(PowerResult),
    Error(ErrorMessage),
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all="snake_case")]
pub enum Scene {
    #[default]
    Office,
    Game,
    Media,
}

/// A random token for this foreground interval only. Zero disables edits.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppScene {
    pub token: u64,
    pub mode: Option<Scene>,
}

fn is_false(value: &bool) -> bool {
    !*value
}

fn default_true() -> bool {
    true
}

fn default_scale_factor() -> f32 {
    1.0
}

fn default_max_fps() -> u32 {
    60
}

fn default_terminal_retention_ms() -> u64 {
    crate::TERMINAL_RETENTION_MS
}

pub fn validate_terminal_size(cols: u16, rows: u16) -> Result<(), String> {
    if cols == 0 || cols > TERMINAL_MAX_COLS || rows == 0 || rows > TERMINAL_MAX_ROWS {
        return Err(format!(
            "terminal size must be 1..={TERMINAL_MAX_COLS} columns and 1..={TERMINAL_MAX_ROWS} rows"
        ));
    }
    Ok(())
}

/// The only choices a client can make. Neither takes any arguments.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostUpdate {
    Check,
    Install,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "phase", rename_all = "snake_case")]
pub enum HostUpdateStatus {
    Checking,
    Current,
    Available { version: String },
    Downloading { version: String, percent: Option<u8> },
    Verifying { version: String },
    Restarting { version: String },
    /// Sent only on a desktop that requested installation confirmation.
    Committed { version: String },
    Failed { reason: UpdateFailure },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UpdateFailure {
    Control,
    Busy,
    Unsupported,
    Permission,
    Network,
    RateLimited,
    Release,
    NoPackage,
    Checksum,
    Package,
    DiskFull,
    RolledBack,
    Install,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Capabilities {
    /// Empty in a desktop Hello, running version in Welcome.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_update: Option<String>,
    /// Request a post-commit notice on this authenticated reconnect.
    #[serde(default, skip_serializing_if = "is_false")]
    pub host_update_commit: bool,
    pub keyboard: bool,
    /// The Host uses Command and Control as distinct Mac modifiers.
    #[serde(default, skip_serializing_if = "is_false")]
    pub macos_keyboard: bool,
    pub mouse_absolute: bool,
    pub mouse_relative: bool,
    pub clipboard_text: bool,
    /// Some(0) in Hello requests live Host policy. In Welcome zero denies
    /// access and a positive generation allows it, independent of device sync.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clipboard_policy: Option<u64>,
    /// Desktop Hello requests 0. Welcome returns the current control epoch
    /// for text only (0 while paused). Absence means no negotiation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text_control_epoch: Option<u64>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub video_stream: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub webrtc_lan: bool,
    /// Negotiated full ICE. Absent for legacy peers, false for isolated loopback.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub webrtc_ice: Option<bool>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub audio_stream: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub pcm_s16le: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub host_scene: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub gamepad: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub app_scene: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub gpui_bt601_surface: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub video_visibility: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub frosted_preview: bool,
    /// Client accepts a lightly-frosted static PNG preview in `DesktopSnapshot.image`.
    #[serde(default, skip_serializing_if = "is_false")]
    pub desktop_preview_image: bool,
    /// Use a desktop-scoped input token across video codec resets.
    #[serde(default, skip_serializing_if = "is_false")]
    pub desktop_input: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub hevc_recovery: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub video_policy: bool,
    /// Highest `VideoPolicy::max_mbps` that the Host accepts. Absent in older
    /// Hosts, which accept `VideoPolicy::LEGACY_MAX`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub video_max_mbps: Option<u16>,
    /// The Host samples the desktop at the requested frame rate, up to this
    /// value, and accepts `VideoPolicy::max_fps`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub video_max_fps: Option<u16>,
    /// The Host accepts `VideoPolicy::start_mbps` as the automatic-mode starting
    /// bitrate hint (never a fixed ceiling).
    #[serde(default, skip_serializing_if = "is_false")]
    pub video_start_mbps: bool,
    /// Running status retains desktop dimensions when an IDR changes coding size.
    #[serde(default, skip_serializing_if = "is_false")]
    pub adaptive_encoding: bool,
    /// Both peers understand the intermediate 1080p and 1440p coding sizes.
    #[serde(default, skip_serializing_if = "is_false")]
    pub adaptive_encoding_steps: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub terminal: bool,
    /// The client resolves stable diagnostic IDs in session errors and status reasons.
    #[serde(default, skip_serializing_if = "is_false")]
    pub diagnostic_ids: bool,
    /// The client reports its mode after `welcome`, also when it only watches.
    #[serde(default, skip_serializing_if = "is_false")]
    pub control_state: bool,
    /// Both peers have probed and verified real Office 4:4:4 HEVC support.
    #[serde(default, skip_serializing_if = "is_false")]
    pub office_chroma_444: bool,
    /// The Host can add a dedicated extended display for this visit.
    #[serde(default, skip_serializing_if = "is_false")]
    pub virtual_display: bool,
    /// Optional independent bidirectional file and directory transfer support.
    #[serde(default, skip_serializing_if = "is_false")]
    pub file_transfer: bool,
    /// Optional authorized file clipboard copy/paste metadata sync support.
    #[serde(default, skip_serializing_if = "is_false")]
    pub file_clipboard: bool,
    /// Desktop file offers require explicit, live Host confirmation.
    #[serde(default, skip_serializing_if = "is_false")]
    pub file_clipboard_state: bool,
    /// Copied images over their own connection, after live Host confirmation.
    #[serde(default, skip_serializing_if = "is_false")]
    pub clipboard_image: bool,
    /// Optional isolated single-application catalog, safe launch, and window streaming.
    #[serde(default, skip_serializing_if = "is_false")]
    pub remote_apps: bool,
    /// Optional per-process audio isolation (Process Loopback) for single-app sessions.
    #[serde(default, skip_serializing_if = "is_false")]
    pub remote_app_audio: bool,
    /// Host supports static lightly-frosted snapshots of running remote app windows.
    #[serde(default, skip_serializing_if = "is_false")]
    pub remote_app_snapshots: bool,
    /// The Host can shut down or put itself to sleep for a paired app
    /// client, over a one-shot `SessionRequest::Power` connection.
    #[serde(default, skip_serializing_if = "is_false")]
    pub power: bool,
    /// The Host supports cursor suppression at startup and live SetCursorMode
    /// changes. DXGI can omit the overlay and WGC can disable cursor capture.
    /// The Linux portal embeds its cursor and does not opt in.
    #[serde(default, skip_serializing_if = "is_false")]
    pub local_synced_cursor: bool,
}

impl Default for Capabilities {
    fn default() -> Self {
        Self {
            host_update: None,
            host_update_commit: false,
            keyboard: true,
            macos_keyboard: false,
            mouse_absolute: true,
            mouse_relative: false,
            clipboard_text: true,
            clipboard_policy: None,
            text_control_epoch: None,
            video_stream: false,
            webrtc_lan: false,
            webrtc_ice: None,
            audio_stream: false,
            pcm_s16le: false,
            host_scene: false,
            gamepad: false,
            app_scene: false,
            gpui_bt601_surface: false,
            video_visibility: false,
            frosted_preview: false,
            desktop_preview_image: false,
            desktop_input: false,
            hevc_recovery: false,
            video_policy: false,
            video_max_mbps: None,
            video_max_fps: None,
            video_start_mbps: false,
            adaptive_encoding: false,
            adaptive_encoding_steps: false,
            terminal: false,
            diagnostic_ids: false,
            control_state: false,
            office_chroma_444: false,
            virtual_display: false,
            file_transfer: false,
            file_clipboard: false,
            file_clipboard_state: false,
            clipboard_image: false,
            remote_apps: false,
            remote_app_audio: false,
            remote_app_snapshots: false,
            local_synced_cursor: false,
            power: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairRequest {
    pub client_id: String,
    pub client_name: String,
    pub pairing_code: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairResponse {
    pub approved: bool,
    pub host_id: String,
    pub host_name: String,
    pub auth_token: Option<String>,
    pub reason: Option<String>,
    /// Physical network interfaces of the Host, for wake-on-LAN. Absent
    /// from older Hosts and from rejected requests.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub physical_interfaces: Option<Vec<PhysicalInterface>>,
}
/// One physical network interface of a Host, as recorded by a client for
/// wake-on-LAN. Loopback, tunnel/VPN and virtual interfaces are excluded.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PhysicalInterface {
    pub name: String,
    /// Lowercase colon-separated hex, e.g. `aa:bb:cc:dd:ee:ff`.
    pub mac_address: String,
    pub kind: PhysicalInterfaceKind,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PhysicalInterfaceKind {
    Ethernet,
    Wireless,
    Other,
}
/// What a paired app client asks a Host to do with its own power state.
/// Sleep uses the Host's sleep configuration on macOS and Linux; on
/// Windows it requests S3 sleep only.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PowerAction {
    Shutdown,
    Sleep,
}
/// The Host's answer to a `SessionRequest::Power`. `accepted` means the
/// Host will act; `reason` is a stable code when it refuses, for example
/// `power_permission_denied`, `power_unsupported` or `power_failed`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PowerResult {
    pub accepted: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hello {
    pub client_id: String,
    pub client_name: String,
    pub auth_token: String,
    pub capabilities: Capabilities,
    /// Absent means the legacy desktop control session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<SessionRequest>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SessionRequest {
    Desktop,
    Terminal {
        cols: u16,
        rows: u16,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        resume: Option<TerminalResume>,
    },
    FileTransfer {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        root_hint: Option<String>,
    },
    /// One image of the desktop session of the same client. After `welcome`
    /// the sender writes exactly the offered number of PNG bytes.
    ClipboardImage {
        update_id: String,
        direction: crate::ClipboardImageDirection,
    },
    /// Lightweight authenticated catalog query for authorized apps and open windows.
    AppCatalog,
    /// Isolated single-application session bound to one independent main window.
    RemoteApp {
        target: RemoteAppTarget,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stream_id: Option<u16>,
    },
    /// One frosted preview of the desktop, then the connection ends. Hosts that
    /// do not know it refuse the whole Hello and start nothing.
    Snapshot,
    /// Check whether a previously sent still is still authorized. No capture.
    CheckSnapshot,
    /// One shutdown or sleep request, then the connection ends. Only a
    /// long-term paired app client is authorized; the Host answers with
    /// `PowerResult` before acting.
    Power { action: PowerAction },
}

impl SessionRequest {
    pub fn terminal_size(&self) -> Option<(u16, u16)> {
        match self {
            Self::Terminal { cols, rows, .. } => Some((*cols, *rows)),
            Self::Desktop
            | Self::FileTransfer { .. }
            | Self::ClipboardImage { .. }
            | Self::AppCatalog
            | Self::RemoteApp { .. } => None,
            | Self::Snapshot
            | Self::CheckSnapshot
            | Self::Power { .. } => None,
        }
    }
}

/// The answer to `SessionRequest::Snapshot`. The Host has blurred it already.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DesktopSnapshot {
    pub preview: crate::FrostedPreview,
    /// Optional higher-resolution lightly-frosted PNG preview. Older Hosts omit
    /// this field and older Clients ignore it, falling back to `preview`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<crate::PreviewImage>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerminalResume {
    pub session_id: String,
    /// Last output sequence already applied by this client.
    pub after_output_seq: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Welcome {
    /// Optional fresh routes from the authenticated Host. Legacy/TCP peers omit this.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub route_ticket: Option<String>,
    pub session_id: String,
    pub host_id: String,
    pub host_name: String,
    pub capabilities: Capabilities,
    pub heartbeat_interval_ms: u32,
    pub heartbeat_timeout_ms: u32,
    pub control_enabled: bool,
    pub clipboard_enabled: bool,
    pub selected_display: Option<DisplayInfo>,
    pub displays: Vec<DisplayInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal: Option<TerminalWelcome>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_transfer: Option<FileTransferWelcome>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_catalog: Option<Box<AppCatalogWelcome>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_app: Option<Box<RemoteAppWelcome>>,
    /// Physical network interfaces of the Host, refreshed on every
    /// connection so a client can wake it later. Absent from older Hosts
    /// and from non-app clients.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub physical_interfaces: Option<Vec<PhysicalInterface>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerminalWelcome {
    pub session_id: String,
    pub resumed: bool,
    pub cols: u16,
    pub rows: u16,
    #[serde(default = "default_terminal_retention_ms")]
    pub retention_ms: u64,
    pub buffer_start_seq: u64,
    pub next_output_seq: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ping {
    pub seq: u64,
    pub sent_at_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pong {
    pub seq: u64,
    pub sent_at_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DisplayState {
    pub displays: Vec<DisplayInfo>,
    pub selected_display_id: Option<String>,
    pub layout_revision: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SelectDisplay {
    pub display_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ControlState {
    /// Host permission, or the permission observed by the UI taking control.
    /// This never changes the meaning of active or authorizes other formats.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text_control_epoch: Option<u64>,
    pub active: bool,
    pub reason: String,
}

/// Target routing destination for remote input events.
/// Defaults to full-display routing (`Display { display_id: None }`) for 100% v1 compatibility.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "target_kind", rename_all = "snake_case")]
pub enum InputTarget {
    Display {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        display_id: Option<String>,
    },
    Window {
        stream_id: u16,
    },
}

impl Default for InputTarget {
    fn default() -> Self {
        Self::Display { display_id: None }
    }
}

impl InputTarget {
    pub fn is_default(&self) -> bool {
        matches!(self, Self::Display { display_id: None })
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InputEventMessage {
    pub seq: u64,
    pub event: InputEvent,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub video_epoch: Option<u32>,
    #[serde(default, skip_serializing_if = "InputTarget::is_default")]
    pub target: InputTarget,
}

impl InputEventMessage {
    pub fn display(seq: u64, event: InputEvent) -> Self {
        Self {
            seq,
            event,
            video_epoch: None,
            target: InputTarget::default(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum InputEvent {
    Key {
        key: KeyCode,
        pressed: bool,
        repeat: bool,
    },
    MouseMoveAbs {
        x: f64,
        y: f64,
    },
    MouseButton {
        button: MouseButton,
        pressed: bool,
    },
    MouseWheel {
        delta_x: i32,
        delta_y: i32,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseAllInput {
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClipboardToggle {
    pub enabled: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClipboardUpdate {
    pub update_id: String,
    pub source_device_id: String,
    pub host_seq: Option<u64>,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClipboardAck {
    pub update_id: String,
    pub host_seq: u64,
    pub applied: bool,
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VideoCodec {
    Hevc,
    H264,
    Av1,
}

impl VideoCodec {
    pub fn to_wire_byte(self) -> u8 {
        match self {
            Self::Hevc => 1,
            Self::H264 => 2,
            Self::Av1 => 3,
        }
    }

    pub fn from_wire_byte(value: u8) -> Option<Self> {
        match value {
            1 => Some(Self::Hevc),
            2 => Some(Self::H264),
            3 => Some(Self::Av1),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Hevc => "HEVC",
            Self::H264 => "H.264",
            Self::Av1 => "AV1",
        }
    }
}

/// Chroma subsampling format of the encoded video stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VideoChroma {
    #[default]
    Yuv420,
    Yuv444,
}

impl VideoChroma {
    pub fn label(self) -> &'static str {
        match self {
            Self::Yuv420 => "4:2:0",
            Self::Yuv444 => "4:4:4",
        }
    }
}

/// Capture target reservation for unified Display (M1) and per-Window (M4) streaming.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CaptureTarget {
    Display {
        display_id: String,
    },
    Window {
        hwnd: u64,
        pid: u32,
        #[serde(default = "default_true")]
        include_popups: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StreamCursorMode {
    #[default]
    RemoteOnly,
    LocalSynced,
}

impl StreamCursorMode {
    /// Whether the Host draws its cursor into the captured/streamed frames.
    pub fn draws_host_cursor(self) -> bool {
        matches!(self, Self::RemoteOnly)
    }

    /// Default cursor mode for a newly started stream.
    ///
    /// Game mode (including relative-mouse / pointer-lock input) always uses
    /// `RemoteOnly`: the Host cursor is composited into the frame and the
    /// client hides its local cursor, preserving existing game behaviour.
    /// Viewers do not send pointer positions, so a stream they watch must
    /// also keep `RemoteOnly` or the Host cursor disappears from the frame
    /// and the viewer is left blind. Non-game, controlling streams use
    /// `LocalSynced` only when the Host negotiated
    /// `Capabilities::local_synced_cursor`, so the Host suppresses its
    /// cursor in the frame and the client renders a single local cursor.
    /// Against an older Host that cannot honor `LocalSynced`, streams fall
    /// back to `RemoteOnly` instead of leaving no cursor.
    pub fn default_for(
        game: bool,
        controlling: bool,
        host_supports_local_synced: bool,
    ) -> Self {
        if game || !controlling || !host_supports_local_synced {
            Self::RemoteOnly
        } else {
            Self::LocalSynced
        }
    }
}

/// Policy for the single active network video stream. None selects automatic
/// adaptation. The limit is decimal Mbps of video, not measured link capacity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct VideoPolicy {
    pub game: bool,
    pub max_mbps: Option<u16>,
    /// New frame rate for the running stream. Sent only to a Host that reports
    /// `Capabilities::video_max_fps`. Other Hosts keep `StartStream::max_fps`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_fps: Option<u16>,
    /// Request 4:4:4 chroma during non-game Office scenes. Sent only when both
    /// peers negotiated `Capabilities::office_chroma_444`.
    #[serde(default, skip_serializing_if = "is_false")]
    pub office_chroma_444: bool,
    /// Preferred starting bitrate in decimal Mbps for automatic mode (never a
    /// hard cap). Sent only when `max_mbps` is `None` and the Host reports
    /// `Capabilities::video_start_mbps`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_mbps: Option<u16>,
}

impl Default for VideoPolicy {
    fn default() -> Self {
        Self {
            game: true,
            max_mbps: None,
            max_fps: None,
            office_chroma_444: false,
            start_mbps: None,
        }
    }
}

impl VideoPolicy {
    pub const MIN: u16 = 2;
    /// HEVC level 5.2 High tier, the limit for 4K at 120 fps.
    pub const MAX: u16 = 240;
    /// A Host that does not report `Capabilities::video_max_mbps` ends the
    /// session on any higher limit.
    pub const LEGACY_MAX: u16 = 45;

    /// A limit above `MAX` is no error. It just never takes effect, so that a
    /// newer client cannot lose its session over it.
    pub fn valid(self) -> bool {
        self.max_mbps.is_none_or(|v| v >= Self::MIN)
            && self.start_mbps.is_none_or(|v| v >= Self::MIN)
    }

    /// Preferred starting bitrate in bps for automatic mode. Never imposes a cap.
    pub fn auto_start_bps(self) -> Option<u32> {
        if self.max_mbps.is_some() {
            return None;
        }
        self.start_mbps
            .map(|mbps| u32::from(mbps.clamp(Self::MIN, Self::MAX)) * 1_000_000)
    }

    /// Manual caps leave 5% headroom for keyframe variation and control/audio.
    /// Automatic mode relies on the measured path and the limit of the codec.
    pub fn video_budget_bps(self) -> u32 {
        self.max_mbps.map_or(u32::MAX, |mbps| {
            (u32::from(mbps.clamp(Self::MIN, Self::MAX)) * 950_000).max(2_000_000)
        })
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StartStream {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy: Option<VideoPolicy>,
    #[serde(default)]
    pub stream_id: u16,
    pub target: CaptureTarget,
    #[serde(default)]
    pub codec_prefs: Vec<VideoCodec>,
    #[serde(default)]
    pub max_width: u32,
    #[serde(default)]
    pub max_height: u32,
    #[serde(default = "default_scale_factor")]
    pub scale_factor: f32,
    #[serde(default = "default_max_fps")]
    pub max_fps: u32,
    #[serde(default)]
    pub cursor_mode: StreamCursorMode,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StopStream {
    #[serde(default)]
    pub stream_id: u16,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequestIdr {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub epoch: Option<u32>,
    /// Slot zero in this decoder was actually decoded, not merely received.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decoded_ltr: Option<u16>,
    #[serde(default)]
    pub stream_id: u16,
    #[serde(default)]
    pub reason: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VideoStreamState {
    Starting,
    Running,
    Stopped,
    SecureDesktopProtected,
    Unsupported,
    Error,
}

/// Sanitized, wire-safe record of one encoder probe, skip, init failure, or
/// runtime failure. Raw driver strings and local paths are never sent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VideoEncoderAttempt {
    pub backend: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codec: Option<VideoCodec>,
    pub stage: String,
    pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<i64>,
    pub diagnostic_id: String,
}

/// Optional encoder selection, fallback, and failure diagnostics carried on
/// `VideoStreamStatus`. Older peers omit or ignore this field.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VideoEncoderDiagnostics {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend: Option<String>,
    pub preference: String,
    /// Input pixel/chroma format (`nv12` or `ayuv`).
    pub pixel_format: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub fallback_used: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub recovery_retry_used: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_failure: Option<VideoEncoderAttempt>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attempts: Vec<VideoEncoderAttempt>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VideoStreamStatus {
    /// The media epoch of the keyframe successfully sent for this window.
    /// Absent for desktop streams, legacy peers and non-running states.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_epoch: Option<u32>,
    #[serde(default)]
    pub stream_id: u16,
    pub state: VideoStreamState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codec: Option<VideoCodec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub encoder_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fps: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Actual effective chroma format of the running stream. Absent from older Hosts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chroma: Option<VideoChroma>,
    /// Stable diagnostic ID (`deskpane:chroma_*`) explaining why 4:4:4 is inactive or fell back.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chroma_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub encoder_diagnostics: Option<VideoEncoderDiagnostics>,
    /// In-process flag: this Starting status is a media-only restart
    /// of the same desktop, so input stays bound. Never sent on the
    /// wire, keeping the state encoding compatible with old peers.
    #[serde(skip)]
    pub media_restart: bool,
    /// Effective cursor mode of the running stream. Absent from older
    /// Hosts and non-running states. A Host that could not suppress its
    /// cursor reports `RemoteOnly` here even when `LocalSynced` was
    /// requested, so the client can adopt the fallback instead of
    /// showing a second cursor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor_mode: Option<StreamCursorMode>,
}

/// Default audio streaming parameters (M2 low-latency LAN profile: 48 kHz Stereo 5 ms Opus).
pub const AUDIO_SAMPLE_RATE_HZ: u32 = 48_000;
pub const AUDIO_CHANNELS: u8 = 2;
pub const AUDIO_FRAME_DURATION_MS: u16 = 5;
pub const AUDIO_FRAME_SAMPLES_PER_CHANNEL: usize = 240;
pub const AUDIO_DEFAULT_BITRATE_BPS: u32 = 128_000;

fn default_audio_stream_id() -> u16 {
    crate::BROADCAST_STREAM_ID
}

fn default_audio_sample_rate() -> u32 {
    AUDIO_SAMPLE_RATE_HZ
}

fn default_audio_channels() -> u8 {
    AUDIO_CHANNELS
}

fn default_audio_frame_duration_ms() -> u16 {
    AUDIO_FRAME_DURATION_MS
}

fn default_audio_bitrate_bps() -> u32 {
    AUDIO_DEFAULT_BITRATE_BPS
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AudioCodec {
    #[default]
    Opus,
    PcmS16le,
}

impl AudioCodec {
    pub fn to_wire_byte(self) -> u8 {
        match self {
            Self::Opus => 1,
            Self::PcmS16le => 2,
        }
    }

    pub fn from_wire_byte(value: u8) -> Option<Self> {
        match value {
            1 => Some(Self::Opus),
            2 => Some(Self::PcmS16le),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Opus => "Opus",
            Self::PcmS16le => "PCM S16LE",
        }
    }
}

/// Audio capture scope reservation for system-wide (M2) and per-window Process Loopback (M4).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum AudioCaptureMode {
    #[default]
    #[serde(alias = "system_wide")]
    SystemAll,
    ProcessLoopback {
        pid: u32,
    },
    SelectedWindows {
        #[serde(default)]
        pids: Vec<u32>,
    },
    FocusedWindowOnly,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StartAudioStream {
    #[serde(default = "default_audio_stream_id")]
    pub stream_id: u16,
    #[serde(default)]
    pub capture_mode: AudioCaptureMode,
    #[serde(default)]
    pub codec: AudioCodec,
    #[serde(default = "default_audio_sample_rate")]
    pub sample_rate: u32,
    #[serde(default = "default_audio_channels")]
    pub channels: u8,
    #[serde(default = "default_audio_frame_duration_ms")]
    pub frame_duration_ms: u16,
    #[serde(default = "default_audio_bitrate_bps")]
    pub bitrate_bps: u32,
}

impl StartAudioStream {
    /// Auto and explicit PCM share the same bilateral route requirement.
    pub fn auto_format(local: bool, remote: bool) -> (AudioCodec, u32) {
        if local && remote {
            (AudioCodec::PcmS16le, 1_536_000)
        } else {
            (AudioCodec::Opus, AUDIO_DEFAULT_BITRATE_BPS)
        }
    }

    pub fn default_low_latency() -> Self {
        Self {
            stream_id: default_audio_stream_id(),
            capture_mode: AudioCaptureMode::SystemAll,
            codec: AudioCodec::Opus,
            sample_rate: AUDIO_SAMPLE_RATE_HZ,
            channels: AUDIO_CHANNELS,
            frame_duration_ms: AUDIO_FRAME_DURATION_MS,
            bitrate_bps: AUDIO_DEFAULT_BITRATE_BPS,
        }
    }
}

impl Default for StartAudioStream {
    fn default() -> Self {
        Self::default_low_latency()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StopAudioStream {
    #[serde(default = "default_audio_stream_id")]
    pub stream_id: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AudioStreamState {
    Starting,
    Running,
    Stopped,
    Unsupported,
    Error,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioStreamStatus {
    /// First datagram sequence of this process audio start, including wrap to zero.
    /// Older senders omit the boundary and restart at one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_seq: Option<u16>,
    #[serde(default = "default_audio_stream_id")]
    pub stream_id: u16,
    pub state: AudioStreamState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codec: Option<AudioCodec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sample_rate: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channels: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frame_duration_ms: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bitrate_bps: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Registration generation for in-process teardown matching only;
    /// never sent on the wire.
    #[serde(skip)]
    pub generation: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    UnsupportedVersion,
    Unauthorized,
    SessionBusy,
    InvalidMessage,
    PayloadTooLarge,
    ControlDisabled,
    Unsupported,
    TerminalUnavailable,
    TerminalPermissionDenied,
    TerminalSessionNotFound,
    TerminalSessionExpired,
    TerminalClosed,
    FileTransferUnavailable,
    FileTransferPermissionDenied,
    FileTransferPathDenied,
    FileTransferConflict,
    FileTransferIntegrityMismatch,
    FileTransferCancelled,
    FileTransferNotFound,
    RemoteAppUnavailable,
    RemoteAppNotFound,
    RemoteAppLaunchFailed,
    RemoteAppWindowRestricted,
    RemoteAppClosed,
    /// No preview right now, for example while the screen is locked.
    SnapshotUnavailable,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerminalInput {
    /// Base64-encoded bytes. Input is never buffered for a detached session.
    pub data: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerminalResize {
    pub cols: u16,
    pub rows: u16,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerminalClose {
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerminalOutput {
    pub session_id: String,
    pub seq: u64,
    /// Base64-encoded output bytes, at most 32 KiB per chunk.
    pub data: String,
    pub replay: bool,
    /// True when the requested after-sequence predates the bounded ring buffer.
    pub truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerminalExit {
    pub session_id: String,
    pub exit_code: Option<i32>,
    pub reason: String,
}

/// A display mode as requested by a client. `refresh_hz` is the refresh rate
/// of the display, not the frame rate of the network stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct DisplayMode {
    pub width: u32,
    pub height: u32,
    pub refresh_hz: u32,
}

impl DisplayMode {
    pub const MIN_WIDTH: u32 = 640;
    pub const MIN_HEIGHT: u32 = 480;
    pub const MAX_WIDTH: u32 = 7680;
    pub const MAX_HEIGHT: u32 = 4320;
    pub const MIN_REFRESH_HZ: u32 = 24;
    pub const MAX_REFRESH_HZ: u32 = 240;
    /// Pixel rate of 7680x4320 at 60 Hz, which also covers 3840x2160 at 240 Hz.
    pub const MAX_PIXELS_PER_SECOND: u64 = 7680 * 4320 * 60;

    pub const fn new(width: u32, height: u32, refresh_hz: u32) -> Self {
        Self { width, height, refresh_hz }
    }

    pub fn validate(&self) -> Result<(), String> {
        if !(Self::MIN_WIDTH..=Self::MAX_WIDTH).contains(&self.width)
            || !(Self::MIN_HEIGHT..=Self::MAX_HEIGHT).contains(&self.height)
        {
            return Err(format!(
                "display size must be {}..={} by {}..={} pixels",
                Self::MIN_WIDTH, Self::MAX_WIDTH, Self::MIN_HEIGHT, Self::MAX_HEIGHT
            ));
        }
        if !self.width.is_multiple_of(2) || !self.height.is_multiple_of(2) {
            return Err("display width and height must be even".into());
        }
        if !(Self::MIN_REFRESH_HZ..=Self::MAX_REFRESH_HZ).contains(&self.refresh_hz) {
            return Err(format!(
                "display refresh rate must be {}..={} Hz",
                Self::MIN_REFRESH_HZ, Self::MAX_REFRESH_HZ
            ));
        }
        let rate = u64::from(self.width) * u64::from(self.height) * u64::from(self.refresh_hz);
        if rate > Self::MAX_PIXELS_PER_SECOND {
            return Err("display pixel rate is too high".into());
        }
        Ok(())
    }

    /// Parses `2560x1440@120`, also with `×` and spaces.
    pub fn parse(text: &str) -> Option<Self> {
        let text: String = text.chars().filter(|c| !c.is_whitespace()).collect();
        let text = text.to_ascii_lowercase().replace('×', "x");
        let (size, hz) = text.split_once('@')?;
        let hz = hz.strip_suffix("hz").unwrap_or(hz);
        let (w, h) = size.split_once('x')?;
        let mode = Self::new(w.parse().ok()?, h.parse().ok()?, hz.parse().ok()?);
        mode.validate().ok().map(|()| mode)
    }
}

impl std::fmt::Display for DisplayMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}x{}@{}", self.width, self.height, self.refresh_hz)
    }
}

/// The mode the Host actually reads back. The refresh rate is exact, so
/// 59.94 Hz appears as 59940 millihertz.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActualDisplayMode {
    pub width: u32,
    pub height: u32,
    pub refresh_millihz: u32,
}

impl ActualDisplayMode {
    /// Whole hertz when the rate is within 0.5 Hz of the request.
    pub fn matches(&self, requested: &DisplayMode) -> bool {
        self.width == requested.width
            && self.height == requested.height
            && self.refresh_millihz.abs_diff(requested.refresh_hz * 1000) < 500
    }
}

/// Client request for the virtual display of this visit. `Some` adds the
/// display or changes its mode or layout, `None` removes it. Only the client
/// with control may send it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VirtualDisplayRequest {
    /// A final removal ends this visit, including when this is the only display.
    #[serde(default, skip_serializing_if = "is_false")]
    pub exit: bool,
    pub mode: Option<DisplayMode>,
    #[serde(default)]
    pub layout: VirtualDisplayLayout,
}

/// How the virtual display joins the desktop.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VirtualDisplayLayout {
    /// Replaces the original main display: mirrors it when it supports the
    /// exact requested mode, otherwise temporarily turns it off while the
    /// virtual display becomes main at the requested mode. Never silently
    /// downgrades or switches to extend.
    #[default]
    Replace,
    /// Always temporarily turns off the original main display and runs the
    /// virtual display as main at the requested mode, leaving unrelated
    /// displays untouched.
    ReplaceOnly,
    /// Shows the same picture as the main display, which gets the requested
    /// mode, or the closest shared mode it supports, for the visit.
    Mirror,
    /// Extends the desktop as one more display in the requested mode.
    Extend,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VirtualDisplayState {
    /// The Host cannot add a display now. `reason` explains why.
    Unavailable,
    /// No display of this visit exists.
    Off,
    /// The display is being added or its mode changed.
    Starting,
    /// The display exists and is selected for streaming.
    Active,
    /// The last request failed. Any display of the visit was removed or kept
    /// in its previous mode, see `actual`.
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VirtualDisplayStatus {
    pub state: VirtualDisplayState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requested: Option<DisplayMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actual: Option<ActualDisplayMode>,
    /// Current display ID. It can change after the display reappears.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_id: Option<String>,
    /// Stable diagnostic ID, see `diagnostic_ids`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Modes the display offers now. Empty when unknown.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub modes: Vec<DisplayMode>,
    /// Layout originally requested for the active lease. The actual
    /// layout may differ, including when a monitor returns during setup.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requested_layout: Option<VirtualDisplayLayout>,
    /// How the display is part of the desktop now, while it is on the desktop.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub layout: Option<VirtualDisplayLayout>,
    /// No other monitor is connected: there is nothing to replace or mirror,
    /// and the virtual display is used on its own.
    #[serde(default, skip_serializing_if = "is_false")]
    pub alone: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorMessage {
    pub code: ErrorCode,
    pub message: String,
    pub fatal: bool,
}

/// Cumulative within a single StartStream. Times share the host's local
/// monotonic origin, never the client's clock.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VideoStartup {
    pub first_poll_ms: Option<u64>,
    pub first_image_ms: Option<u64>,
    pub first_encoded_ms: Option<u64>,
    pub first_sent_ms: Option<u64>,
    pub wait_timeouts: u32,
    pub pointer_only: u32,
    pub missing_texture: u32,
    pub snapshot_unavailable: u32,
    pub snapshot_blank: u32,
    pub snapshot_copied: u32,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TraceStage {
    #[default]
    Complete,
    QueueFull,
    Expired,
    OpenTimeout,
    OpenFailed,
    WriteTimeout,
    WriteFailed,
    PeerStop,
    HeaderTimeout,
    PayloadTimeout,
    PeerReset,
    ReadFailed,
    Invalid,
    Reorder,
    Late,
    Gap,
    Requested,
    Oversize,
    Superseded,
    NoReceipt,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuicDelta {
    pub sample_us: u64,
    pub loss: u64,
    pub lost_bytes: u64,
    pub blocked: u64,
    pub stream_blocked: u64,
    pub uni_blocked: u64,
    pub max_stream_data: u64,
    pub stops: u64,
    pub resets: u64,
    pub cwnd: u64,
}

/// Endpoint-relative times only. Fixed fields, no arbitrary data from either peer.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VideoTrace {
    pub at_us: u64,
    pub epoch: Option<u32>,
    pub seq: Option<u16>,
    pub uni: Option<u64>,
    pub stage: TraceStage,
    pub bytes: u32,
    pub progress: u32,
    pub last_progress_us: u64,
    pub queue_us: u64,
    pub open_us: u64,
    pub elapsed_us: u64,
    pub deadline_ms: u32,
    pub reset_sent: bool,
    pub stop_sent: bool,
    pub quic: Option<QuicDelta>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read: Option<VideoReadTrace>,
}

/// Local diagnostics only. Offsets exclude the media header. A gap records
/// the first non-contiguous range observed, even if it was later filled.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VideoReadTrace {
    pub slots_at_accept: u8,
    pub contiguous: u32,
    pub out_of_order: u32,
    pub first_gap: Option<(u32, u32)>,
    pub gap_at_exit: Option<(u32, u32)>,
    pub high_water: u32,
    pub fin: bool,
    pub deadline_drain: bool,
    pub timeout: Option<ReadDeadline>,
    pub deadline_late_us: u64,
    pub max_poll_interval_us: u64,
    pub max_wake_to_poll_us: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReadDeadline {
    Header,
    Idle,
    Total,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecoveryCause {
    OversizeDelta,
    OversizeIdr,
    OversizeRepair,
    QueueFull,
    SendExpired,
    SendFailed,
    SendTimeout,
    DeliveryExpired,
    PeerStopped,
    Requested,
    NoReceipt,
    #[serde(other)]
    Other,
}

/// First trigger per window, before changing epoch or reducing the path rate.
/// The rejected payload and its local limit exclude the media header. Flight
/// sizes include it and describe the last selected path, not a reservation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecoveryTrigger {
    pub cause: RecoveryCause,
    pub epoch: u32,
    pub seq: u16,
    pub bytes: u32,
    pub limit: u32,
    pub target_bps: u32,
    pub in_flight_bytes: u64,
    pub delta_window_bytes: Option<u64>,
    pub additional: u32,
}

/// Largest game delta outside the normal flight window in this interval.
/// Capture observations are from the latest poll, not a GPU completion fence.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeltaSpike {
    pub epoch: u32,
    pub seq: u16,
    pub bytes: u32,
    pub previous_bytes: Option<u32>,
    pub capture_gap_us: Option<i64>,
    pub marked_ltr: bool,
    pub changed_permille: Option<u16>,
    pub encoder_bps: u32,
    pub previous_encoder_bps: Option<u32>,
    pub target_bps: u32,
    pub rtt_us: Option<u64>,
    pub receipt_bps: u64,
    pub in_flight_bytes: u64,
    pub window_bytes: u64,
    pub single_bytes: u64,
    pub preflight_cut: bool,
    pub count: u32,
    pub cuts: u32,
}

/// Sent only after negotiation. No wall time or input contents.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostWindow {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub game_buffer: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub game_burst_mbps: Option<std::num::NonZeroU16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub game_spike_pace_mbps: Option<std::num::NonZeroU16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delta_spike: Option<DeltaSpike>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovery_trigger: Option<RecoveryTrigger>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy: Option<VideoPolicy>,
    #[serde(default)]
    pub encoder_bps: u32,
    #[serde(default)]
    pub budget_skips: u32,
    #[serde(default)]
    pub hold_skips: u32,
    #[serde(default)]
    pub pressure_skips: u32,
    #[serde(default)]
    pub pointer_updates: u32,
    #[serde(default)]
    pub encoder_restarts: u32,
    #[serde(default)]
    pub recovery_ltr: u32,
    #[serde(default)]
    pub recovery_small: u32,
    #[serde(default)]
    pub recovery_full: u32,
    #[serde(default)]
    pub recovery_bytes: u32,
    #[serde(default)]
    pub recovery_seq: u16,
    #[serde(default)]
    pub recovery_epoch: u32,
    #[serde(default)]
    pub recovery_timeouts: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub startup: Option<VideoStartup>,
    pub duration_ms: u64,
    /// Desktop picture updates before frame limiting in this window. Count
    /// surplus updates once, excluding idle polls, pointer-only and reused frames.
    /// Zero means measured inactivity. Omit when the source cannot report it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_updates: Option<u32>,
    pub captured: u32,
    pub idle: u32,
    pub reused: u32,
    pub capture_max_us: u64,
    pub convert_max_us: u64,
    pub encode_max_us: u64,
    pub encoded: u32,
    pub queue_max_us: u64,
    pub queue_peak_seq: u16,
    pub send_peak_seq: u16,
    pub peak_epoch: u32,
    pub peak_100ms_bytes: u64,
    pub expired: u32,
    pub send_failed: u32,
    pub queue_full: u32,
    pub skipped: u32,
    pub timeouts: u32,
    pub send_max_us: u64,
    pub sent: u32,
    pub bytes: u64,
    pub idrs: u32,
    pub peak_bytes: u32,
    pub peak_seq: u16,
    pub input_count: u32,
    pub inject_max_us: u64,
    pub target_bps: u32,
    pub target_fps: u32,
    pub rate_set: bool,
    pub rate_readback: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct VideoHealth {
    #[serde(default, skip_serializing_if = "is_false")]
    pub repair: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_epoch: Option<u32>,
    /// Whether this epoch shows the user's ordinary desktop, with nothing masked
    /// as protected. False on lock, login and elevation screens. Absent when the
    /// Host cannot tell. Clients keep a picture only when it is true.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ordinary: Option<bool>,
    /// Only the Host may derive this color field. Never authorize local extraction.
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "crate::preview::optional")]
    pub preview: Option<crate::FrostedPreview>,
    pub epoch: u32,
    pub latest: Option<u16>,
    pub window: Option<HostWindow>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct VideoPresented {
    pub epoch: u32,
    pub seq: u16,
}

/// A full snapshot for the one controller owned by this desktop session.
/// None unplugs it. The epoch follows the same rules as keyboard input.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GamepadMessage {
    pub video_epoch: Option<u32>,
    pub state: Option<GamepadState>,
}

/// XInput button bits, signed stick pairs (positive Y up), unsigned triggers.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GamepadState {
    pub buttons: u16,
    pub sticks: [i16; 4],
    pub triggers: [u8; 2],
}

/// Preserve aspect ratio to even-pixel rounding, including portrait outputs.
/// Both ends must agree exactly before mapping a picture to desktop coordinates.
pub fn coding_step((w, h): (u32, u32), short: u32) -> Option<(u32, u32)> {
    if !matches!(short, 1080 | 1440) {
        return None;
    }
    let (x, y) = if w >= h { (short * 16 / 9, short) } else { (short, short * 16 / 9) };
    if w == 0 || h == 0 || (w <= x && h <= y) {
        return None;
    }
    let (w, h, x, y) = (u64::from(w), u64::from(h), u64::from(x), u64::from(y));
    let size = ((x.min(w * y / h) as u32) & !1, (y.min(h * x / w) as u32) & !1);
    (size.0.min(size.1) >= 16).then_some(size)
}
