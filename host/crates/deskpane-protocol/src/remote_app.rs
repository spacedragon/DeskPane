use serde::{Deserialize, Serialize};

use crate::input::{DisplayInfo, VirtualPoint};

/// Stream ID range reserved for single-application window sessions (`0` = full display, `65535` = broadcast).
pub const REMOTE_APP_MIN_STREAM_ID: u16 = 1;
pub const REMOTE_APP_MAX_STREAM_ID: u16 = u16::MAX - 1;
pub const REMOTE_APP_MAX_CATALOG_ENTRIES: usize = 512;
pub const REMOTE_APP_MAX_WINDOWS: usize = 256;
pub const REMOTE_APP_MAX_SNAPSHOT_WINDOWS: usize = 16;
pub const REMOTE_APP_SNAPSHOT_MAX_WIDTH: u32 = 280;
pub const REMOTE_APP_SNAPSHOT_MAX_HEIGHT: u32 = 180;
pub const REMOTE_APP_SNAPSHOT_MAX_PNG_BYTES: usize = 32 * 1024;
pub const REMOTE_APP_MAX_ID_BYTES: usize = 128;
pub const REMOTE_APP_MAX_TEXT_BYTES: usize = 512;
pub const REMOTE_APP_MIN_WIDTH: u32 = 160;
pub const REMOTE_APP_MIN_HEIGHT: u32 = 120;
pub const REMOTE_APP_MAX_WIDTH: u32 = 7680;
pub const REMOTE_APP_MAX_HEIGHT: u32 = 4320;

fn is_false(value: &bool) -> bool {
    !*value
}

fn default_true() -> bool {
    true
}

/// Validates an opaque Host-issued application or window identifier.
/// Rejects path separators, whitespace, and control characters so arbitrary
/// executable paths or command lines can never pass wire validation.
pub fn validate_opaque_remote_id(label: &str, value: &str) -> Result<(), String> {
    if value.is_empty() || value.len() > REMOTE_APP_MAX_ID_BYTES {
        return Err(format!(
            "{label} must be 1..={REMOTE_APP_MAX_ID_BYTES} bytes"
        ));
    }
    if !value
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b':' | b'-' | b'_' | b'.'))
        || value.contains("..")
    {
        return Err(format!("{label} contains disallowed characters"));
    }
    Ok(())
}

pub fn validate_remote_app_stream_id(stream_id: u16) -> Result<(), String> {
    if !(REMOTE_APP_MIN_STREAM_ID..=REMOTE_APP_MAX_STREAM_ID).contains(&stream_id) {
        return Err(format!(
            "remote app stream_id must be in {REMOTE_APP_MIN_STREAM_ID}..={REMOTE_APP_MAX_STREAM_ID}"
        ));
    }
    Ok(())
}

pub fn validate_remote_app_resize(width: u32, height: u32) -> Result<(), String> {
    if !(REMOTE_APP_MIN_WIDTH..=REMOTE_APP_MAX_WIDTH).contains(&width)
        || !(REMOTE_APP_MIN_HEIGHT..=REMOTE_APP_MAX_HEIGHT).contains(&height)
    {
        return Err(format!(
            "remote app size must be {REMOTE_APP_MIN_WIDTH}..={REMOTE_APP_MAX_WIDTH} by {REMOTE_APP_MIN_HEIGHT}..={REMOTE_APP_MAX_HEIGHT}"
        ));
    }
    Ok(())
}

/// Rectangle in Host virtual desktop coordinates (physical pixels).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct RemoteWindowRect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

impl RemoteWindowRect {
    pub fn right(self) -> i32 {
        self.x.saturating_add(self.width as i32)
    }

    pub fn bottom(self) -> i32 {
        self.y.saturating_add(self.height as i32)
    }

    pub fn contains(self, px: i32, py: i32) -> bool {
        self.width > 0
            && self.height > 0
            && px >= self.x
            && px < self.right()
            && py >= self.y
            && py < self.bottom()
    }

    pub fn union(self, other: Self) -> Self {
        if self.width == 0 || self.height == 0 {
            return other;
        }
        if other.width == 0 || other.height == 0 {
            return self;
        }
        let left = self.x.min(other.x);
        let top = self.y.min(other.y);
        let right = self.right().max(other.right());
        let bottom = self.bottom().max(other.bottom());
        Self {
            x: left,
            y: top,
            width: right.saturating_sub(left).max(0) as u32,
            height: bottom.saturating_sub(top).max(0) as u32,
        }
    }
}

/// Authorized application entry enumerated by the Host.
/// Clients only ever reference `app_id`; no local path or command line is accepted from clients.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteAppEntry {
    pub app_id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub publisher: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
    #[serde(default = "default_true")]
    pub launchable: bool,
}

/// Independent top-level main window on the Host that can be inspected or attached.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RemoteWindowInfo {
    pub window_id: String,
    pub hwnd: u64,
    pub pid: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_id: Option<String>,
    pub app_name: String,
    pub title: String,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub dpi_scale: f64,
    #[serde(default, skip_serializing_if = "is_false")]
    pub minimized: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub elevated: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub protected: bool,
    #[serde(default = "default_true")]
    pub attachable: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unavailable_reason: Option<String>,
    /// Effective capture bounds when owned menus/dialogs extend beyond the main window.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub composite_rect: Option<RemoteWindowRect>,
}

impl RemoteWindowInfo {
    pub fn main_rect(&self) -> RemoteWindowRect {
        RemoteWindowRect {
            x: self.x,
            y: self.y,
            width: self.width,
            height: self.height,
        }
    }

    pub fn effective_rect(&self) -> RemoteWindowRect {
        self.composite_rect.unwrap_or_else(|| self.main_rect())
    }
}

/// Client target when opening a `SessionRequest::RemoteApp` connection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum RemoteAppTarget {
    /// Launch an authorized catalog application by its Host-issued `app_id`.
    Launch { app_id: String },
    /// Attach an already running independent top-level main window by its Host-issued `window_id`.
    Attach { window_id: String },
}

impl RemoteAppTarget {
    pub fn validate(&self) -> Result<(), String> {
        match self {
            Self::Launch { app_id } => validate_opaque_remote_id("app_id", app_id),
            Self::Attach { window_id } => validate_opaque_remote_id("window_id", window_id),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RemoteAppLifecycleState {
    Launching,
    Active,
    Minimized,
    Unavailable,
    Closed,
}

/// Per-application audio isolation status. When unavailable, the Host stays silent
/// and never falls back to system-wide audio capture.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum RemoteAppAudioIsolation {
    Available { pid: u32 },
    Unavailable { reason: String },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AppCatalogWelcome {
    pub session_id: String,
    #[serde(default)]
    pub apps: Vec<RemoteAppEntry>,
    #[serde(default)]
    pub windows: Vec<RemoteWindowInfo>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RemoteAppWelcome {
    pub session_id: String,
    pub stream_id: u16,
    pub window: RemoteWindowInfo,
    pub audio_isolation: RemoteAppAudioIsolation,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub disabled_features: Vec<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub read_only: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RemoteAppsList {
    #[serde(default)]
    pub apps: Vec<RemoteAppEntry>,
    #[serde(default)]
    pub windows: Vec<RemoteWindowInfo>,
}

/// Request static lightly-frosted snapshots for a bounded set of running remote
/// application windows over an authenticated `AppCatalog` session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteAppSnapshotRequest {
    #[serde(default)]
    pub window_ids: Vec<String>,
}

/// One static lightly-frosted window snapshot (or `None` when the window is
/// minimized, protected, elevated, or otherwise not capturable).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteAppSnapshot {
    pub window_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<crate::PreviewImage>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RemoteAppStateUpdate {
    pub stream_id: u16,
    pub state: RemoteAppLifecycleState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window: Option<RemoteWindowInfo>,
    pub audio_isolation: RemoteAppAudioIsolation,
    #[serde(default, skip_serializing_if = "is_false")]
    pub read_only: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub focused: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteAppResize {
    pub stream_id: u16,
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteAppMove {
    pub stream_id: u16,
    pub x: i32,
    pub y: i32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteAppFocus {
    pub stream_id: u16,
    #[serde(default = "default_true")]
    pub restore: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteAppQuit {
    pub stream_id: u16,
    pub confirm: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteAppQuitResult {
    pub stream_id: u16,
    pub accepted: bool,
    pub closed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Maps normalized `[0.0, 1.0]` coordinates within a captured single-window frame
/// (`window_rect` in Host virtual desktop pixels) to a virtual desktop coordinate
/// and Win32 `SendInput` absolute coordinate (`0..=65535`).
///
/// The resulting pixel is always clamped inside `window_rect` so coordinates never
/// escape the bound window frame.
pub fn map_normalized_to_window_virtual_desktop(
    norm_x: f64,
    norm_y: f64,
    window_rect: RemoteWindowRect,
    all_displays: &[DisplayInfo],
) -> Option<VirtualPoint> {
    if window_rect.width == 0 || window_rect.height == 0 || !norm_x.is_finite() || !norm_y.is_finite()
    {
        return None;
    }

    let cx = norm_x.clamp(0.0, 1.0);
    let cy = norm_y.clamp(0.0, 1.0);

    let max_x = window_rect.width.saturating_sub(1) as f64;
    let max_y = window_rect.height.saturating_sub(1) as f64;

    let desktop_x = window_rect.x.saturating_add((cx * max_x).round() as i32);
    let desktop_y = window_rect.y.saturating_add((cy * max_y).round() as i32);

    let (v_min_x, v_min_y, v_max_x, v_max_y) = if all_displays.is_empty() {
        (
            window_rect.x,
            window_rect.y,
            window_rect.right(),
            window_rect.bottom(),
        )
    } else {
        let mut min_x = i32::MAX;
        let mut min_y = i32::MAX;
        let mut max_vx = i32::MIN;
        let mut max_vy = i32::MIN;
        for d in all_displays {
            min_x = min_x.min(d.x);
            min_y = min_y.min(d.y);
            max_vx = max_vx.max(d.x.saturating_add(d.width as i32));
            max_vy = max_vy.max(d.y.saturating_add(d.height as i32));
        }
        (min_x, min_y, max_vx, max_vy)
    };

    let v_width = (i64::from(v_max_x) - i64::from(v_min_x)).max(1) as f64;
    let v_height = (i64::from(v_max_y) - i64::from(v_min_y)).max(1) as f64;

    let rel_x = ((i64::from(desktop_x) - i64::from(v_min_x)) as f64 / (v_width - 1.0).max(1.0))
        .clamp(0.0, 1.0);
    let rel_y = ((i64::from(desktop_y) - i64::from(v_min_y)) as f64 / (v_height - 1.0).max(1.0))
        .clamp(0.0, 1.0);

    Some(VirtualPoint {
        desktop_x,
        desktop_y,
        win32_abs_x: (rel_x * 65535.0).round() as i32,
        win32_abs_y: (rel_y * 65535.0).round() as i32,
    })
}
