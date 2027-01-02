use crate::clipboard_image::{ClipboardImage, EncodedImage};
use std::path::PathBuf;
use std::sync::Mutex;

use deskpane_protocol::{
    DesktopSnapshot, DisplayInfo, FrostedPreview, KeyCode, MouseButton, VirtualPoint,
};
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

pub type MouseMoveHook = Box<dyn FnMut(VirtualPoint) + Send>;
/// Runs for every preview, so that a test can act during the capture.
pub type PreviewSource = Box<dyn Fn() -> Result<FrostedPreview, String> + Send>;
/// Optional full snapshot source returning both the legacy field and lightly-frosted PNG.
pub type SnapshotSource = Box<dyn Fn() -> Result<DesktopSnapshot, String> + Send>;

/// Deterministic in-memory desktop backend for automated tests and macOS loopback smoke tests.
pub struct MockDesktopBackend {
    displays: Mutex<Vec<DisplayInfo>>,
    inputs: Mutex<Vec<RecordedInput>>,
    cursor_pos: Mutex<Option<(i32, i32)>>,
    constrained_cursor: Mutex<Option<(i32, i32)>>,
    on_mouse_move: Mutex<Option<MouseMoveHook>>,
    reject_key_up: std::sync::atomic::AtomicBool,
    reject_button_up: std::sync::atomic::AtomicBool,
    reject_next_key_up: std::sync::atomic::AtomicBool,
    reject_next_button_up: std::sync::atomic::AtomicBool,
    #[cfg(test)]
    pub(crate) on_key: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    clipboard_text: Mutex<Option<String>>,
    clipboard_tx: broadcast::Sender<String>,
    clipboard_files: Mutex<Option<Vec<PathBuf>>>,
    clipboard_files_tx: broadcast::Sender<Vec<PathBuf>>,
    clipboard_image: Mutex<Option<ClipboardImage>>,
    clipboard_image_tx: broadcast::Sender<()>,
    /// Without it, copies carry no selection, as on platforms that have none.
    #[cfg(test)]
    pub(crate) text_samples: Option<Box<dyn Fn() -> super::text_samples::TextSamples + Send + Sync>>,
    #[cfg(test)]
    pub(crate) refuse_text_open: bool,
    #[cfg(test)]
    pub(crate) image_reads: std::sync::atomic::AtomicUsize,
    /// One-shot checkpoint after the mock has copied pixels, before encoding.
    pub after_image_read: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    /// Fails image writes, as when another program holds the clipboard.
    pub clipboard_busy: std::sync::atomic::AtomicBool,
    wakes: std::sync::atomic::AtomicUsize,
    /// What `preview` returns. Without one, previews are not supported.
    pub preview: Mutex<Option<PreviewSource>>,
    /// Optional richer snapshot source returning a lightly-frosted PNG preview.
    pub preview_snapshot: Mutex<Option<SnapshotSource>>,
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
            cursor_pos: Mutex::new(None),
            constrained_cursor: Mutex::new(None),
            on_mouse_move: Mutex::new(None),
            reject_key_up: Default::default(),
            reject_button_up: Default::default(),
            reject_next_key_up: Default::default(),
            reject_next_button_up: Default::default(),
            #[cfg(test)]
            on_key: Default::default(),
            clipboard_text: Mutex::new(None),
            clipboard_tx,
            clipboard_files: Mutex::new(None),
            clipboard_files_tx,
            clipboard_image: Mutex::new(None),
            clipboard_image_tx: broadcast::channel(4).0,
            #[cfg(test)]
            text_samples: None,
            #[cfg(test)]
            refuse_text_open: false,
            #[cfg(test)]
            image_reads: Default::default(),
            after_image_read: Default::default(),
            clipboard_busy: Default::default(),
            wakes: Default::default(),
            preview: Mutex::new(None),
            preview_snapshot: Mutex::new(None),
        }
    }
}

impl MockDesktopBackend {
    #[cfg(test)]
    pub(crate) fn listener_drained(&self) -> bool {
        self.clipboard_tx.receiver_count() == 1 && self.clipboard_tx.is_empty()
    }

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

    /// Simulates OS cursor clamping (e.g. `ClipCursor` or elevated boundary)
    /// where `inject_mouse_move` succeeds (`Ok(())`) yet `cursor_position()`
    /// remains constrained at a different coordinate.
    pub fn set_constrained_cursor(&self, pos: Option<(i32, i32)>) {
        *self.constrained_cursor.lock().unwrap() = pos;
    }

    /// Installs an optional deterministic callback invoked during `inject_mouse_move`
    /// (for testing mid-input control handoffs without re-entrant deadlocks).
    pub fn set_on_mouse_move(&self, hook: Option<MouseMoveHook>) {
        *self.on_mouse_move.lock().unwrap() = hook;
    }

    /// Simulate a temporarily inaccessible desktop during a handoff.
    pub fn reject_key_up(&self, reject: bool) {
        self.reject_key_up.store(reject, std::sync::atomic::Ordering::Release);
    }

    /// Simulate a temporarily inaccessible desktop for button ups.
    pub fn reject_button_up(&self, reject: bool) {
        self.reject_button_up.store(reject, std::sync::atomic::Ordering::Release);
    }

    /// Reject the next key/button up once, then accept again.
    pub fn reject_next_key_up(&self) {
        self.reject_next_key_up.store(true, std::sync::atomic::Ordering::Release);
    }
    pub fn reject_next_button_up(&self) {
        self.reject_next_button_up.store(true, std::sync::atomic::Ordering::Release);
    }

    /// Simulates a user on the Windows desktop copying new text (`WM_CLIPBOARDUPDATE`).
    pub fn simulate_local_clipboard_copy(&self, text: impl Into<String>) {
        let text = text.into();
        *self.clipboard_image.lock().unwrap() = None;
        *self.clipboard_text.lock().unwrap() = Some(text.clone());
        let _ = self.clipboard_tx.send(text);
    }

    /// Simulates a user on the Host copying local files onto the clipboard (`CF_HDROP`).
    pub fn simulate_local_clipboard_files_copy(&self, paths: Vec<PathBuf>) {
        *self.clipboard_files.lock().unwrap() = Some(paths.clone());
        let _ = self.clipboard_files_tx.send(paths);
    }

    /// Simulates a user on the Host copying an image, for example a screenshot.
    pub fn simulate_local_clipboard_image_copy(&self, image: ClipboardImage) {
        *self.clipboard_text.lock().unwrap() = None;
        *self.clipboard_image.lock().unwrap() = Some(image);
        let _ = self.clipboard_image_tx.send(());
    }

    pub fn clipboard_image(&self) -> Option<ClipboardImage> {
        self.clipboard_image.lock().unwrap().clone()
    }
}

impl DesktopBackend for MockDesktopBackend {
    fn simulated(&self) -> bool {
        true
    }

    fn preview_supported(&self) -> bool {
        self.preview.lock().unwrap().is_some() || self.preview_snapshot.lock().unwrap().is_some()
    }

    fn preview(&self, _display_id: &str) -> Result<FrostedPreview, String> {
        if let Some(source) = self.preview.lock().unwrap().as_ref() {
            return source();
        }
        self.preview_snapshot
            .lock()
            .unwrap()
            .as_ref()
            .expect("supported")()
            .map(|snap| snap.preview)
    }

    fn preview_snapshot(&self, _display_id: &str) -> Result<DesktopSnapshot, String> {
        if let Some(source) = self.preview_snapshot.lock().unwrap().as_ref() {
            return source();
        }
        self.preview.lock().unwrap().as_ref().expect("supported")().map(|preview| {
            DesktopSnapshot {
                preview,
                image: None,
            }
        })
    }

    fn list_displays(&self) -> Result<Vec<DisplayInfo>, String> {
        Ok(self.displays.lock().unwrap().clone())
    }

    fn wake_displays(&self) {
        self.wakes.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }

    fn inject_key(&self, key: KeyCode, pressed: bool, repeat: bool) -> Result<(), String> {
        #[cfg(test)]
        {
            let hook = self.on_key.lock().unwrap().take();
            if let Some(check) = hook {
                check();
            }
        }
        if !pressed && self.reject_next_key_up.swap(false, std::sync::atomic::Ordering::AcqRel) {
            return Err("mock rejects first key up".into());
        }
        if !pressed && self.reject_key_up.load(std::sync::atomic::Ordering::Acquire) {
            return Err("desktop temporarily inaccessible".into());
        }
        self.inputs.lock().unwrap().push(RecordedInput::Key {
            key,
            pressed,
            repeat,
        });
        Ok(())
    }

    fn inject_mouse_move(&self, point: VirtualPoint) -> Result<(), String> {
        let mut hook = self.on_mouse_move.lock().unwrap().take();
        if let Some(ref mut cb) = hook {
            cb(point);
        }
        if let Some(cb) = hook {
            let mut slot = self.on_mouse_move.lock().unwrap();
            if slot.is_none() {
                *slot = Some(cb);
            }
        }
        *self.cursor_pos.lock().unwrap() = Some((point.desktop_x, point.desktop_y));
        self.inputs
            .lock()
            .unwrap()
            .push(RecordedInput::MouseMove(point));
        Ok(())
    }

    fn cursor_position(&self) -> Result<Option<(i32, i32)>, String> {
        if let Some(pos) = *self.constrained_cursor.lock().unwrap() {
            return Ok(Some(pos));
        }
        Ok(*self.cursor_pos.lock().unwrap())
    }

    fn inject_mouse_button(&self, button: MouseButton, pressed: bool) -> Result<(), String> {
        if !pressed && self.reject_next_button_up.swap(false, std::sync::atomic::Ordering::AcqRel) {
            return Err("mock rejects first button up".into());
        }
        if !pressed && self.reject_button_up.load(std::sync::atomic::Ordering::Acquire) {
            return Err("mock rejects button up".into());
        }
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
        #[cfg(test)]
        if self.refuse_text_open {
            return Err("OpenClipboard failed".into());
        }
        let owned = text.to_string();
        *self.clipboard_image.lock().unwrap() = None;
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

    #[cfg(test)]
    fn subscribe_text_samples(&self) -> Option<super::text_samples::TextSamples> {
        self.text_samples.as_ref().map(|subscribe| subscribe())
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

    fn clipboard_image_supported(&self) -> bool {
        true
    }

    fn subscribe_clipboard_image_changes(&self) -> Option<broadcast::Receiver<()>> {
        Some(self.clipboard_image_tx.subscribe())
    }

    fn read_clipboard_image(&self) -> Result<Option<ClipboardImage>, String> {
        let image = self.clipboard_image();
        #[cfg(test)]
        self.image_reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let pause = self.after_image_read.lock().unwrap().take();
        if let Some(pause) = pause {
            pause();
        }
        Ok(image)
    }

    fn set_clipboard_image(
        &self,
        image: &EncodedImage,
        current: &(dyn Fn() -> bool + Sync),
    ) -> Result<(), String> {
        let image = image.decode().map_err(|e| e.to_string())?;
        if self.clipboard_busy.load(std::sync::atomic::Ordering::SeqCst) {
            return Err("clipboard is busy".into());
        }
        if !current() {
            return Err("superseded".into());
        }
        *self.clipboard_text.lock().unwrap() = None;
        *self.clipboard_image.lock().unwrap() = Some(image);
        Ok(())
    }

    fn subscribe_clipboard_file_changes(&self) -> Option<broadcast::Receiver<Vec<PathBuf>>> {
        Some(self.clipboard_files_tx.subscribe())
    }
}
