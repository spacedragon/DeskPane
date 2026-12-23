use std::path::PathBuf;
use std::sync::Mutex;

use deskpane_protocol::{DisplayInfo, KeyCode, MouseButton, VirtualPoint};
use tokio::sync::broadcast;

use super::DesktopBackend;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecordedInput {
    Key {
        key: KeyCode,
        pressed: bool,
        repeat: bool,
    },
    MouseMove(VirtualPoint),
    MouseButton {
        button: MouseButton,
        pressed: bool,
    },
    MouseWheel {
        delta_x: i32,
        delta_y: i32,
    },
}

/// Runs for every picture, so that a test can act during the capture.
pub type StillSource = Box<dyn Fn() -> Result<super::Still, String> + Send>;

/// Deterministic in-memory desktop backend for automated tests and macOS loopback smoke tests.
pub struct MockDesktopBackend {
    displays: Mutex<Vec<DisplayInfo>>,
    inputs: Mutex<Vec<RecordedInput>>,
    clipboard_text: Mutex<Option<String>>,
    clipboard_tx: broadcast::Sender<String>,
    clipboard_files: Mutex<Option<Vec<PathBuf>>>,
    clipboard_files_tx: broadcast::Sender<Vec<PathBuf>>,
    wakes: std::sync::atomic::AtomicUsize,
    /// What `still` returns. Without one, pictures are not supported.
    pub still: Mutex<Option<StillSource>>,
    /// As if the screen was locked or a window masked.
    pub covered: std::sync::atomic::AtomicBool,
}

impl Default for MockDesktopBackend {
    fn default() -> Self {
        let (clipboard_tx, _) = broadcast::channel(64);
        let (clipboard_files_tx, _) = broadcast::channel(64);
        Self {
            displays: Mutex::new(vec![
                DisplayInfo {
                    id: "DISPLAY1".to_string(),
                    name: "Primary 4K HDMI".to_string(),
                    x: 0,
                    y: 0,
                    width: 3840,
                    height: 2160,
                    dpi_scale: 1.5,
                    is_primary: true,
                },
                DisplayInfo {
                    id: "DISPLAY2".to_string(),
                    name: "Secondary 1440p".to_string(),
                    x: 3840,
                    y: 0,
                    width: 2560,
                    height: 1440,
                    dpi_scale: 1.0,
                    is_primary: false,
                },
            ]),
            inputs: Mutex::new(Vec::new()),
            clipboard_text: Mutex::new(None),
            clipboard_tx,
            clipboard_files: Mutex::new(None),
            clipboard_files_tx,
            wakes: Default::default(),
            still: Mutex::new(None),
            covered: Default::default(),
        }
    }
}

impl MockDesktopBackend {
    pub fn with_displays(displays: Vec<DisplayInfo>) -> Self {
        let backend = Self::default();
        *backend.displays.lock().unwrap() = displays;
        backend
    }

    pub fn set_displays(&self, displays: Vec<DisplayInfo>) {
        *self.displays.lock().unwrap() = displays;
    }

    pub fn recorded_inputs(&self) -> Vec<RecordedInput> {
        self.inputs.lock().unwrap().clone()
    }

    /// How often the displays were woken up.
    pub fn wakes(&self) -> usize {
        self.wakes.load(std::sync::atomic::Ordering::SeqCst)
    }

    pub fn clear_recorded_inputs(&self) {
        self.inputs.lock().unwrap().clear();
    }

    /// Simulates a user on the Windows desktop copying new text (`WM_CLIPBOARDUPDATE`).
    pub fn simulate_local_clipboard_copy(&self, text: impl Into<String>) {
        let text = text.into();
        *self.clipboard_text.lock().unwrap() = Some(text.clone());
        let _ = self.clipboard_tx.send(text);
    }

    /// Simulates a user on the Host copying local files onto the clipboard (`CF_HDROP`).
    pub fn simulate_local_clipboard_files_copy(&self, paths: Vec<PathBuf>) {
        *self.clipboard_files.lock().unwrap() = Some(paths.clone());
        let _ = self.clipboard_files_tx.send(paths);
    }
}

impl DesktopBackend for MockDesktopBackend {
    fn simulated(&self) -> bool {
        true
    }

    fn list_displays(&self) -> Result<Vec<DisplayInfo>, String> {
        Ok(self.displays.lock().unwrap().clone())
    }

    fn still_supported(&self) -> bool {
        self.still.lock().unwrap().is_some()
    }

    fn still(&self, _display_id: &str, _max_side: u32) -> Result<super::Still, String> {
        self.still.lock().unwrap().as_ref().expect("supported")()
    }

    fn presentable(&self) -> bool {
        !self.covered.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn wake_displays(&self) {
        self.wakes.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }

    fn inject_key(&self, key: KeyCode, pressed: bool, repeat: bool) -> Result<(), String> {
        self.inputs.lock().unwrap().push(RecordedInput::Key {
            key,
            pressed,
            repeat,
        });
        Ok(())
    }

    fn inject_mouse_move(&self, point: VirtualPoint) -> Result<(), String> {
        self.inputs
            .lock()
            .unwrap()
            .push(RecordedInput::MouseMove(point));
        Ok(())
    }

    fn inject_mouse_button(&self, button: MouseButton, pressed: bool) -> Result<(), String> {
        self.inputs
            .lock()
            .unwrap()
            .push(RecordedInput::MouseButton { button, pressed });
        Ok(())
    }

    fn inject_mouse_wheel(&self, delta_x: i32, delta_y: i32) -> Result<(), String> {
        self.inputs
            .lock()
            .unwrap()
            .push(RecordedInput::MouseWheel { delta_x, delta_y });
        Ok(())
    }

    fn set_clipboard_text(&self, text: &str) -> Result<(), String> {
        let owned = text.to_string();
        *self.clipboard_text.lock().unwrap() = Some(owned.clone());
        // Simulate Windows firing WM_CLIPBOARDUPDATE after SetClipboardData.
        let _ = self.clipboard_tx.send(owned);
        Ok(())
    }

    fn get_clipboard_text(&self) -> Result<Option<String>, String> {
        Ok(self.clipboard_text.lock().unwrap().clone())
    }

    fn subscribe_clipboard_changes(&self) -> broadcast::Receiver<String> {
        self.clipboard_tx.subscribe()
    }

    fn get_clipboard_files(&self) -> Result<Option<Vec<PathBuf>>, String> {
        Ok(self.clipboard_files.lock().unwrap().clone())
    }

    fn set_clipboard_files(&self, paths: &[PathBuf]) -> Result<(), String> {
        let owned = paths.to_vec();
        *self.clipboard_files.lock().unwrap() = Some(owned.clone());
        let _ = self.clipboard_files_tx.send(owned);
        Ok(())
    }

    fn subscribe_clipboard_file_changes(&self) -> Option<broadcast::Receiver<Vec<PathBuf>>> {
        Some(self.clipboard_files_tx.subscribe())
    }
}
