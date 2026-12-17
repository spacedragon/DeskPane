use deskpane_protocol::{DisplayInfo, KeyCode, MouseButton, VirtualPoint};
use tokio::sync::broadcast;

use super::DesktopBackend;

/// Explicit platform placeholder for builds without a graphical backend.
///
/// Unlike `MockDesktopBackend`, this type never reports successful input or
/// clipboard writes and never invents a display. Independent terminal sessions
/// use the PTY implementation and do not construct or initialize this backend
/// beyond the cheap in-memory object stored in `HostRuntime`.
pub struct UnsupportedDesktopBackend {
    platform: &'static str,
    clipboard_tx: broadcast::Sender<String>,
}

impl UnsupportedDesktopBackend {
    pub fn new(platform: &'static str) -> Self {
        let (clipboard_tx, _) = broadcast::channel(1);
        Self {
            platform,
            clipboard_tx,
        }
    }

    fn unavailable(&self, operation: &str) -> String {
        format!(
            "{operation} is unavailable: this DeskPane build has no {platform} graphical desktop backend; independent terminals remain available",
            platform = self.platform
        )
    }
}

impl DesktopBackend for UnsupportedDesktopBackend {
    fn desktop_control_supported(&self) -> bool {
        false
    }

    fn clipboard_supported(&self) -> bool {
        false
    }

    fn list_displays(&self) -> Result<Vec<DisplayInfo>, String> {
        Ok(Vec::new())
    }

    fn inject_key(&self, _key: KeyCode, _pressed: bool, _repeat: bool) -> Result<(), String> {
        Err(self.unavailable("keyboard input"))
    }

    fn inject_mouse_move(&self, _point: VirtualPoint) -> Result<(), String> {
        Err(self.unavailable("mouse input"))
    }

    fn inject_mouse_button(&self, _button: MouseButton, _pressed: bool) -> Result<(), String> {
        Err(self.unavailable("mouse input"))
    }

    fn inject_mouse_wheel(&self, _delta_x: i32, _delta_y: i32) -> Result<(), String> {
        Err(self.unavailable("mouse input"))
    }

    fn set_clipboard_text(&self, _text: &str) -> Result<(), String> {
        Err(self.unavailable("clipboard synchronization"))
    }

    fn get_clipboard_text(&self) -> Result<Option<String>, String> {
        Err(self.unavailable("clipboard synchronization"))
    }

    fn subscribe_clipboard_changes(&self) -> broadcast::Receiver<String> {
        self.clipboard_tx.subscribe()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn headless_backend_advertises_nothing_and_rejects_operations() {
        let desktop = UnsupportedDesktopBackend::new("Linux");
        assert!(!desktop.desktop_control_supported());
        assert!(!desktop.clipboard_supported());
        assert!(desktop.list_displays().unwrap().is_empty());
        assert!(desktop.get_clipboard_text().is_err());
        let error = desktop.set_clipboard_text("synthetic").unwrap_err();
        assert!(error.contains("independent terminals remain available"));
    }
}
