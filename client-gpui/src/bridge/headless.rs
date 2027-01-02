//! Placeholder for platforms without a native adapter (BSDs and others).
//!
//! The shared UI, discovery, pairing and terminals work. Video, audio and
//! keyboard capture report that they are unsupported instead of pretending.

use deskpane_i18n as tr;
use std::{sync::Arc, time::Instant};

use async_channel::Receiver;
use deskpane_host::clipboard_image::{EncodedImage, ImageError};
use deskpane_protocol::VideoCodec;

use super::*;

/// No decoder exists, so no value is ever created.
#[derive(Clone)]
pub enum PixelBuffer {}
pub struct SendablePixelBuffer(pub PixelBuffer);

/// An image in the form that the local clipboard takes.
pub type PreparedImage = EncodedImage;

pub mod display {
    use super::PixelBuffer;
    use gpui_kit::*;
    use std::sync::Arc;

    #[derive(Clone)]
    pub enum EarlyFrame {}
    impl EarlyFrame {
        pub fn current() -> Option<Self> {
            None
        }
        pub fn request(self) {
            match self {}
        }
        pub fn set_unsynced_video(self, _unsynced: bool) {}
    pub fn set_frame_rate_range_for_hz(self, _hz: u32) {}
    }

    pub enum SurfaceEvent {
        Committed,
        Presented(f64),
    }
    pub type SurfaceTrace = Arc<dyn Fn(SurfaceEvent) + Send + Sync>;
    pub fn trace_surface(_trace: Option<(usize, SurfaceTrace)>) {}
    pub fn frame_id(frame: &PixelBuffer) -> usize {
        match *frame {}
    }
    pub fn video_surface(frame: PixelBuffer) -> Img {
        match frame {}
    }
}

pub struct NativeBridge {
    shared: Arc<SharedBridgeState>,
}

impl NativeBridge {
    pub fn supports_hevc_444_decode() -> bool {
        false
    }

    pub fn new() -> (
        Self,
        Arc<SharedBridgeState>,
        Receiver<()>,
        Receiver<BridgeEvent>,
    ) {
        let (shared, frames, events) = SharedBridgeState::create();
        (
            Self {
                shared: shared.clone(),
            },
            shared,
            frames,
            events,
        )
    }

    pub fn supported_codecs(&self) -> Vec<VideoCodec> {
        Vec::new()
    }
    pub fn list_video_devices(&self) -> Vec<VideoDeviceInfo> {
        Vec::new()
    }
    pub fn select_video_device(&self, _device_id: Option<&str>) -> Result<(), i32> {
        Err(-1)
    }
    pub fn stop_video(&self) {}
    pub fn open_network_video(
        &self,
        stream_id: u16,
        _codec: VideoCodec,
        _label: Option<&str>,
    ) -> Result<(), i32> {
        self.shared.reset_slot(stream_id);
        Err(-1)
    }
    pub fn discard_video(&self, _keep: Option<u32>) {}
    pub fn take_video_metrics(&self) -> DecoderMetrics {
        DecoderMetrics::default()
    }
    pub fn push_network_video_au(
        &self,
        _stream_id: u16,
        _codec: VideoCodec,
        _data: &[u8],
        _pts_us: u64,
        _frame_tag: u64,
        _is_idr: bool,
    ) -> Result<(), i32> {
        Err(-1)
    }
    pub fn close_network_video(&self, stream_id: u16) {
        self.shared.reset_slot(stream_id);
    }
    pub fn audio_snapshot(&self) -> AudioSnapshot {
        AudioSnapshot {
            state_kind: "error".into(),
            status_description: tr::audio_unsupported_platform().into(),
            ..Default::default()
        }
    }
    pub fn start_network_audio(&self, _: bool, _: u16, _: u32, _: u8, _: u16) -> Result<(), i32> {
        Err(-1)
    }
    pub fn push_network_audio_packet(
        &self,
        _: bool,
        _: u16,
        _: u16,
        _: u64,
        _: &[u8],
    ) -> Result<i32, i32> {
        Err(-1)
    }
    pub fn shared(&self) -> &Arc<SharedBridgeState> {
        &self.shared
    }

    pub fn stop_network_audio(&self) {}
    pub fn start_stream_audio(&self, _: bool, _: u16, _: u32, _: u8, _: u16) -> Result<(), i32> {
        Err(-1)
    }
    pub fn push_stream_audio_packet(
        &self,
        _: bool,
        _: u16,
        _: u16,
        _: u64,
        _: &[u8],
    ) -> Result<i32, i32> {
        Err(-1)
    }
    pub fn stop_stream_audio(&self, _: u16) {}
    pub fn set_stream_audio_muted(&self, _: u16, _: bool) {}
    pub fn set_network_audio_extra_buffer_ms(&self, _extra_ms: f64) {}
    pub fn network_audio_clock_snapshot(&self) -> AudioClockObservation {
        AudioClockObservation::default()
    }
    pub fn mach_now_ns() -> u64 {
        static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
        START.get_or_init(Instant::now).elapsed().as_nanos() as u64 + 1
    }
    pub fn set_audio_muted(&self, _muted: bool) {}
    pub fn toggle_audio_muted(&self) {}
    pub fn set_audio_volume(&self, _volume: f32) {}
    pub fn set_audio_input_auto(&self) {}
    pub fn set_audio_input_off(&self) {}
    pub fn set_audio_input_device(&self, _uid: &str) {}
    pub fn retry_audio_permission(&self) {}
    pub fn set_audio_output_default(&self) {}
    pub fn set_audio_output_device(&self, _uid: &str) {}
    pub fn set_audio_mute_when_inactive(&self, _enabled: bool) {}
    pub fn refresh_audio_devices(&self) {}
    pub fn set_window_active(&self, _active: bool) {}
    pub fn set_cursor_hidden(&self, _hidden: bool, _generation: u64) {}
    pub fn set_key_capture(&self, _active: bool, _system_shortcuts: bool) {}
    pub fn clipboard_change_count() -> i64 {
        0
    }
    /// The change count that a copy will have once it can be read, if there is
    /// one that `clipboard_change_count` does not cover yet.
    pub fn clipboard_pending() -> Option<i64> {
        None
    }
    pub fn clipboard_read_text() -> super::ClipboardText {
        super::ClipboardText::None
    }
    pub fn clipboard_write_string(_text: &str) -> bool {
        false
    }

    /// For something the user does on this computer, such as copying from a
    /// terminal. Works without a session. Desktop sync must never use it.
    pub fn local_clipboard_read_string() -> Option<String> {
        None
    }

    /// See `local_clipboard_read_string`. False if the copy failed.
    pub fn local_clipboard_write_string(_text: &str) -> bool {
        false
    }

    /// Whether text on the clipboard can be read and written here.
    pub fn clipboard_supported() -> bool {
        false
    }

    pub fn clipboard_set_access(_access: super::ClipboardAccess) {}

    /// Independent of `clipboard_supported`, which covers text.
    pub fn clipboard_image_supported() -> bool {
        false
    }

    /// Takes the raw bytes. Nothing if the clipboard also has text or files.
    pub fn clipboard_read_image() -> Result<Option<super::PendingImage>, super::Unreadable> {
        Ok(None)
    }

    /// Verifies and converts. Slow, so call it on a worker.
    pub fn clipboard_prepare_image(image: EncodedImage) -> Result<PreparedImage, ImageError> {
        image.decode()?;
        Ok(image)
    }

    /// Writes only while the change count is still `expected`, and returns
    /// the new one. Otherwise a newer copy stays on the clipboard.
    pub fn clipboard_write_image(_image: PreparedImage, _expected: i64) -> Option<i64> {
        None
    }

    pub fn clipboard_read_file_paths() -> Option<Vec<std::path::PathBuf>> {
        None
    }
    pub fn clipboard_write_file_paths(_paths: &[std::path::PathBuf]) -> bool {
        false
    }
    pub fn pick_local_paths(
        _directories: bool,
        _multiple: bool,
        _title: &str,
    ) -> Vec<std::path::PathBuf> {
        Vec::new()
    }
}
