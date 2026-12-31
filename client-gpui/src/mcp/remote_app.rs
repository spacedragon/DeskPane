//! P4 remote single-application client boundary for local MCP.
//!
//! Aligned with the remote single-application interface coordinated with the
//! single-app implementation (`client-gpui/src/remote_app/`):
//! - Stable IDs: `host_id`, Host-issued opaque `app_id`, Host-issued `window_id`,
//!   `session_id`, and `stream_id` (`1..=65534`).
//! - Fail-closed without full-desktop fallback.
//! - Target-generation / focus checks ensure expired clicks or keys never hit a
//!   different window after focus changes.
//! - Production uses `UnavailableRemoteAppProvider` until the real
//!   `client-gpui/src/remote_app/` service lands; simulated capability is never
//!   reported as delivered.

use std::future::Future;
use std::pin::Pin;

use serde::{Deserialize, Serialize};

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteAppDescriptor {
    pub app_id: String,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteWindowDescriptor {
    pub window_id: String,
    pub app_id: String,
    pub title: String,
    pub focused: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteAppCatalog {
    pub host_id: String,
    pub apps: Vec<RemoteAppDescriptor>,
    pub windows: Vec<RemoteWindowDescriptor>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteAppSessionInfo {
    pub session_id: String,
    pub host_id: String,
    pub app_id: String,
    pub window_id: String,
    pub stream_id: u16,
    pub focused: bool,
    /// Monotonic generation bumped whenever window focus or ownership changes.
    /// Window input calls must present the matching generation.
    pub target_generation: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WindowCaptureFrame {
    pub session_id: String,
    pub window_id: String,
    pub width: u32,
    pub height: u32,
    pub mime_type: String,
    pub image_base64: String,
    pub target_generation: u64,
    pub captured_at_unix_ms: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MouseButton {
    Left,
    Right,
    Middle,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WindowMouseEvent {
    pub x: i32,
    pub y: i32,
    pub button: MouseButton,
    pub double_click: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WindowKeyEvent {
    pub key: String,
    pub pressed: bool,
    pub repeat: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoteAppError {
    /// Remote single-application backend is not yet connected in this build.
    Unavailable,
    HostNotPaired,
    AppNotFound,
    WindowNotFound,
    SessionNotFound,
    /// Window focus changed or target_generation expired; input refused so it
    /// never lands on another window or on the whole desktop.
    FocusChanged,
    CaptureRestricted,
    InputRefused,
    HostRefused,
}

impl RemoteAppError {
    pub const fn reason_code(self) -> &'static str {
        match self {
            Self::Unavailable => "single_app_unavailable",
            Self::HostNotPaired => "host_not_paired",
            Self::AppNotFound => "app_not_found",
            Self::WindowNotFound => "window_not_found",
            Self::SessionNotFound => "session_not_found",
            Self::FocusChanged => "window_focus_changed",
            Self::CaptureRestricted => "window_capture_restricted",
            Self::InputRefused => "window_input_refused",
            Self::HostRefused => "host_refused",
        }
    }

    pub const fn message(self) -> &'static str {
        match self {
            Self::Unavailable => {
                "Remote single-application support is not yet connected on this client (waiting on P3 single-app client integration)"
            }
            Self::HostNotPaired => "Host is not paired with DeskPane",
            Self::AppNotFound => "Requested remote application was not found",
            Self::WindowNotFound => "Requested remote window was not found",
            Self::SessionNotFound => "Remote application session was not found",
            Self::FocusChanged => {
                "Window focus or target generation changed; input refused without desktop fallback"
            }
            Self::CaptureRestricted => {
                "Window capture is restricted or unavailable; full-desktop fallback is disabled"
            }
            Self::InputRefused => "Window input was refused by the session",
            Self::HostRefused => "Host refused the remote application request",
        }
    }
}

/// Minimal client-side interface for P4 single-application MCP tools.
pub trait RemoteAppProvider: Send + Sync {
    fn is_available(&self) -> bool;

    fn list_remote_apps<'a>(
        &'a self,
        host_id: &'a str,
    ) -> BoxFuture<'a, Result<RemoteAppCatalog, RemoteAppError>>;

    fn launch_remote_app<'a>(
        &'a self,
        host_id: &'a str,
        app_id: &'a str,
    ) -> BoxFuture<'a, Result<RemoteAppSessionInfo, RemoteAppError>>;

    fn attach_remote_window<'a>(
        &'a self,
        host_id: &'a str,
        window_id: &'a str,
    ) -> BoxFuture<'a, Result<RemoteAppSessionInfo, RemoteAppError>>;

    fn list_remote_app_sessions(&self) -> Vec<RemoteAppSessionInfo>;

    fn disconnect_remote_app<'a>(
        &'a self,
        session_id: &'a str,
    ) -> BoxFuture<'a, Result<(), RemoteAppError>>;

    fn quit_remote_app<'a>(
        &'a self,
        session_id: &'a str,
        confirm: bool,
    ) -> BoxFuture<'a, Result<(), RemoteAppError>>;

    fn capture_window_frame<'a>(
        &'a self,
        session_id: &'a str,
        expected_window_id: &'a str,
    ) -> BoxFuture<'a, Result<WindowCaptureFrame, RemoteAppError>>;

    fn send_window_mouse<'a>(
        &'a self,
        session_id: &'a str,
        expected_window_id: &'a str,
        expected_target_generation: u64,
        event: WindowMouseEvent,
    ) -> BoxFuture<'a, Result<(), RemoteAppError>>;

    fn send_window_key<'a>(
        &'a self,
        session_id: &'a str,
        expected_window_id: &'a str,
        expected_target_generation: u64,
        event: WindowKeyEvent,
    ) -> BoxFuture<'a, Result<(), RemoteAppError>>;

    fn release_window_input<'a>(
        &'a self,
        session_id: &'a str,
        reason: &'a str,
    ) -> BoxFuture<'a, ()>;

    fn release_all_remote_app_inputs<'a>(&'a self, reason: &'a str) -> BoxFuture<'a, ()>;
}

/// Fail-closed production provider used until the real `client-gpui/src/remote_app/`
/// service lands. Never simulates success.
#[derive(Debug, Default)]
pub struct UnavailableRemoteAppProvider;

impl RemoteAppProvider for UnavailableRemoteAppProvider {
    fn is_available(&self) -> bool {
        false
    }

    fn list_remote_apps<'a>(
        &'a self,
        _host_id: &'a str,
    ) -> BoxFuture<'a, Result<RemoteAppCatalog, RemoteAppError>> {
        Box::pin(async { Err(RemoteAppError::Unavailable) })
    }

    fn launch_remote_app<'a>(
        &'a self,
        _host_id: &'a str,
        _app_id: &'a str,
    ) -> BoxFuture<'a, Result<RemoteAppSessionInfo, RemoteAppError>> {
        Box::pin(async { Err(RemoteAppError::Unavailable) })
    }

    fn attach_remote_window<'a>(
        &'a self,
        _host_id: &'a str,
        _window_id: &'a str,
    ) -> BoxFuture<'a, Result<RemoteAppSessionInfo, RemoteAppError>> {
        Box::pin(async { Err(RemoteAppError::Unavailable) })
    }

    fn list_remote_app_sessions(&self) -> Vec<RemoteAppSessionInfo> {
        Vec::new()
    }

    fn disconnect_remote_app<'a>(
        &'a self,
        _session_id: &'a str,
    ) -> BoxFuture<'a, Result<(), RemoteAppError>> {
        Box::pin(async { Err(RemoteAppError::Unavailable) })
    }

    fn quit_remote_app<'a>(
        &'a self,
        _session_id: &'a str,
        _confirm: bool,
    ) -> BoxFuture<'a, Result<(), RemoteAppError>> {
        Box::pin(async { Err(RemoteAppError::Unavailable) })
    }

    fn capture_window_frame<'a>(
        &'a self,
        _session_id: &'a str,
        _expected_window_id: &'a str,
    ) -> BoxFuture<'a, Result<WindowCaptureFrame, RemoteAppError>> {
        Box::pin(async { Err(RemoteAppError::Unavailable) })
    }

    fn send_window_mouse<'a>(
        &'a self,
        _session_id: &'a str,
        _expected_window_id: &'a str,
        _expected_target_generation: u64,
        _event: WindowMouseEvent,
    ) -> BoxFuture<'a, Result<(), RemoteAppError>> {
        Box::pin(async { Err(RemoteAppError::Unavailable) })
    }

    fn send_window_key<'a>(
        &'a self,
        _session_id: &'a str,
        _expected_window_id: &'a str,
        _expected_target_generation: u64,
        _event: WindowKeyEvent,
    ) -> BoxFuture<'a, Result<(), RemoteAppError>> {
        Box::pin(async { Err(RemoteAppError::Unavailable) })
    }

    fn release_window_input<'a>(
        &'a self,
        _session_id: &'a str,
        _reason: &'a str,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async {})
    }

    fn release_all_remote_app_inputs<'a>(&'a self, _reason: &'a str) -> BoxFuture<'a, ()> {
        Box::pin(async {})
    }
}
