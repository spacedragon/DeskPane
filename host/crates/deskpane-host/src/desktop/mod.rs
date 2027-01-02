pub mod mock;
pub mod text_samples;
#[cfg(not(windows))]
pub mod unsupported;
#[cfg(windows)]
pub mod windows;

use std::path::PathBuf;

use deskpane_protocol::{
    DesktopSnapshot, DisplayInfo, FrostedPreview, KeyCode, MouseButton, VirtualPoint,
};
use tokio::sync::broadcast;

use crate::clipboard_image::{ClipboardImage, EncodedImage};
use text_samples::TextSamples;

/// What a macOS desktop can do with the grants it has now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MacosCapability {
    pub capture: bool,
    pub input: bool,
    pub audio: bool,
    pub guidance: Option<&'static str>,
    pub screen_recording: bool,
    pub accessibility: bool,
}

/// Screen Recording, Accessibility, and whether system audio can be shared.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MacosAccessFlags {
    pub screen_recording: bool,
    pub accessibility: bool,
    pub system_audio: bool,
}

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
    /// Whether `preview` can work here at all.
    fn preview_supported(&self) -> bool {
        false
    }
    /// One picture of a display, already blurred. Fails while the ordinary
    /// desktop is not shown, for example behind the lock screen. May block and
    /// binds its thread to the input desktop meanwhile.
    fn preview(&self, _display_id: &str) -> Result<FrostedPreview, String> {
        Err("no previews on this platform".into())
    }
    /// One lightly-frosted preview of a display, including both the legacy
    /// color field and (when supported) a lightly-frosted static PNG image.
    fn preview_snapshot(&self, display_id: &str) -> Result<DesktopSnapshot, String> {
        self.preview(display_id).map(|preview| DesktopSnapshot { preview, image: None })
    }
    /// Turns on displays that only sleep, as any input of the visitor would.
    fn wake_displays(&self) {}
    fn inject_key(&self, key: KeyCode, pressed: bool, repeat: bool) -> Result<(), String>;
    fn inject_mouse_move(&self, point: VirtualPoint) -> Result<(), String>;
    /// Returns the actual current OS cursor position in virtual-desktop pixel
    /// coordinates when observable (`GetCursorPos` on Windows). Used by isolated
    /// single-application sessions to confirm a move actually landed at the
    /// intended target before injecting clicks or scroll events.
    fn cursor_position(&self) -> Result<Option<(i32, i32)>, String> {
        Ok(None)
    }
    fn inject_mouse_button(&self, button: MouseButton, pressed: bool) -> Result<(), String>;
    fn inject_mouse_wheel(&self, delta_x: i32, delta_y: i32) -> Result<(), String>;
    fn set_clipboard_text(&self, text: &str) -> Result<(), String>;
    fn get_clipboard_text(&self) -> Result<Option<String>, String>;
    fn subscribe_clipboard_changes(&self) -> broadcast::Receiver<String>;

    /// The same copies, each with the selection it was read from. A session
    /// that reads the desktop directly then uses these instead, to tell a copy
    /// made before a grant from one that is merely delivered after it.
    ///
    /// `None` if this backend cannot number its reads.
    fn subscribe_text_samples(&self) -> Option<TextSamples> {
        None
    }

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

    /// Whether this build can read and write images on the desktop clipboard.
    /// Independent of `clipboard_supported`, which covers text.
    fn clipboard_image_supported(&self) -> bool {
        false
    }

    /// Says that the user copied an image, without reading it. Never reports
    /// what `set_clipboard_image` wrote, nor a copy that has text or files.
    fn subscribe_clipboard_image_changes(&self) -> Option<broadcast::Receiver<()>> {
        None
    }

    /// The image on the clipboard now. `None` if there is none, or if the
    /// clipboard also has text or files. Blocks, so call it from a worker.
    fn read_clipboard_image(&self) -> Result<Option<ClipboardImage>, String> {
        Ok(None)
    }

    /// Replaces the clipboard with an image. Blocks, so call it from a worker.
    ///
    /// Convert first. Then, with the clipboard open and before emptying it,
    /// give up if `current` returns false: permission or a newer copy came
    /// between.
    fn set_clipboard_image(
        &self,
        _image: &EncodedImage,
        _current: &(dyn Fn() -> bool + Sync),
    ) -> Result<(), String> {
        Err("image clipboard unsupported on this desktop backend".into())
    }

    /// A short diagnostic id when remote input is off, for the local page.
    fn permission_notice(&self) -> Option<&'static str> {
        None
    }

    fn macos_capability(&self) -> Option<MacosCapability> {
        None
    }

    fn macos_access_flags(&self) -> Option<MacosAccessFlags> {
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
    #[cfg(target_os = "macos")]
    {
        crate::macos::MacosDesktop::system()
    }
    #[cfg(all(not(windows), not(target_os = "linux"), not(target_os = "macos")))]
    {
        tracing::warn!("Non-Windows platform detected; using simulated desktop backend");
        std::sync::Arc::new(mock::MockDesktopBackend::default())
    }
}
