pub mod mock;
#[cfg(not(windows))]
pub mod unsupported;
#[cfg(windows)]
pub mod windows;

use deskpane_protocol::{DisplayInfo, KeyCode, MouseButton, VirtualPoint};
use tokio::sync::broadcast;

/// Platform abstraction for Windows desktop operations (displays, input injection, clipboard).
pub trait DesktopBackend: Send + Sync {
    fn simulated(&self) -> bool {
        false
    }

    /// False on headless builds where keyboard and mouse events must not be
    /// advertised or silently acknowledged as injected.
    fn desktop_control_supported(&self) -> bool {
        true
    }

    /// Whether this build can read and write the local desktop clipboard.
    fn clipboard_supported(&self) -> bool {
        true
    }

    fn list_displays(&self) -> Result<Vec<DisplayInfo>, String>;
    /// Turns on displays that only sleep, as any input of the visitor would.
    fn wake_displays(&self) {}
    fn inject_key(&self, key: KeyCode, pressed: bool, repeat: bool) -> Result<(), String>;
    fn inject_mouse_move(&self, point: VirtualPoint) -> Result<(), String>;
    fn inject_mouse_button(&self, button: MouseButton, pressed: bool) -> Result<(), String>;
    fn inject_mouse_wheel(&self, delta_x: i32, delta_y: i32) -> Result<(), String>;
    fn set_clipboard_text(&self, text: &str) -> Result<(), String>;
    fn get_clipboard_text(&self) -> Result<Option<String>, String>;
    fn subscribe_clipboard_changes(&self) -> broadcast::Receiver<String>;
}

pub fn create_default_backend(use_mock: bool) -> std::sync::Arc<dyn DesktopBackend> {
    if use_mock {
        return std::sync::Arc::new(mock::MockDesktopBackend::default());
    }

    #[cfg(windows)]
    {
        std::sync::Arc::new(windows::WindowsDesktopBackend::new())
    }
    #[cfg(target_os = "linux")]
    {
        std::sync::Arc::new(unsupported::UnsupportedDesktopBackend::new("Linux"))
    }
    #[cfg(all(not(windows), not(target_os = "linux")))]
    {
        tracing::warn!("Non-Windows platform detected; using simulated desktop backend");
        std::sync::Arc::new(mock::MockDesktopBackend::default())
    }
}
