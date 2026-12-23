pub mod mock;
#[cfg(not(windows))]
pub mod unsupported;
#[cfg(windows)]
pub mod windows;

use std::path::PathBuf;

use deskpane_protocol::{DisplayInfo, KeyCode, MouseButton, VirtualPoint};
use tokio::sync::broadcast;

/// Platform abstraction for Windows desktop operations (displays, input injection, clipboard).
/// A sharp picture. It must never leave this computer or reach a file.
pub struct Still {
    pub width: u32,
    pub height: u32,
    /// Top-down rows without padding, four bytes for each pixel.
    pub bgra: Vec<u8>,
}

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
    /// Whether `still` can work here at all.
    fn still_supported(&self) -> bool {
        false
    }
    /// One picture of a display, scaled down to `max_side`. Call it like
    /// `presentable`. Refuses whatever that refuses, also during the copy.
    fn still(&self, _display_id: &str, _max_side: u32) -> Result<Still, String> {
        Err("no pictures on this platform".into())
    }
    /// Whether the local user has their ordinary desktop in front of them,
    /// unlocked and with nothing masked. False if that is unknown. May block
    /// and binds its thread to the input desktop meanwhile.
    fn presentable(&self) -> bool {
        false
    }
    /// Turns on displays that only sleep, as any input of the visitor would.
    fn wake_displays(&self) {}
    fn inject_key(&self, key: KeyCode, pressed: bool, repeat: bool) -> Result<(), String>;
    fn inject_mouse_move(&self, point: VirtualPoint) -> Result<(), String>;
    fn inject_mouse_button(&self, button: MouseButton, pressed: bool) -> Result<(), String>;
    fn inject_mouse_wheel(&self, delta_x: i32, delta_y: i32) -> Result<(), String>;
    fn set_clipboard_text(&self, text: &str) -> Result<(), String>;
    fn get_clipboard_text(&self) -> Result<Option<String>, String>;
    fn subscribe_clipboard_changes(&self) -> broadcast::Receiver<String>;

    /// Reads file paths currently on the OS clipboard (`CF_HDROP` on Windows), if supported.
    fn get_clipboard_files(&self) -> Result<Option<Vec<PathBuf>>, String> {
        Ok(None)
    }

    /// Writes local file paths onto the OS clipboard (`CF_HDROP` on Windows), if supported.
    fn set_clipboard_files(&self, _paths: &[PathBuf]) -> Result<(), String> {
        Err("file clipboard unsupported on this desktop backend".into())
    }

    /// Subscribes to local OS file clipboard copy events, if supported.
    fn subscribe_clipboard_file_changes(&self) -> Option<broadcast::Receiver<Vec<PathBuf>>> {
        None
    }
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
