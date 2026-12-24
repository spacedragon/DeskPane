//! Windows adapter: Media Foundation decoding, WASAPI playback, a focused
//! keyboard hook and the user clipboard. Capture cards are not supported yet.

use deskpane_i18n as tr;
mod audio;
mod clipboard;
pub mod display;
mod input;
mod synthetic;
mod video;

use std::{
    collections::HashMap,
    sync::{Arc, OnceLock},
};

use async_channel::Receiver;
use deskpane_host::clipboard_image::{EncodedImage, ImageError};
use deskpane_protocol::VideoCodec;
use gpui_d3d11::video::VideoFrame;
use parking_lot::Mutex;

use super::*;

pub type PixelBuffer = Arc<VideoFrame>;
pub struct SendablePixelBuffer(pub PixelBuffer);

/// An image in the form that the local clipboard takes.
pub use clipboard::PreparedImage;

/// QueryPerformanceCounter in nanoseconds. WASAPI and the renderer report
/// times on the same clock.
fn now_ns() -> u64 {
    (gpui_d3d11::video::now_secs() * 1e9) as u64
}

#[derive(Default)]
struct State {
    video: HashMap<u16, video::NetworkVideo>,
    keyboard: input::Keyboard,
}

pub struct NativeBridge {
    shared: Arc<SharedBridgeState>,
    state: Mutex<State>,
    audio: audio::Player,
    codecs: OnceLock<Vec<VideoCodec>>,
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
                state: Mutex::default(),
                audio: audio::Player::default(),
                codecs: OnceLock::new(),
            },
            shared,
            frames,
            events,
        )
    }

    /// Codecs to offer a Host, in order of preference.
    pub fn supported_codecs(&self) -> Vec<VideoCodec> {
        self.codecs.get_or_init(video::supported).clone()
    }

    // Capture cards are not supported on Windows yet.
    pub fn list_video_devices(&self) -> Vec<VideoDeviceInfo> {
        Vec::new()
    }

    pub fn select_video_device(&self, _device_id: Option<&str>) -> Result<(), i32> {
        self.shared.reset_slot(0);
        Err(-1)
    }

    pub fn stop_video(&self) {
        self.close_network_video(0);
    }

    pub fn open_network_video(
        &self,
        stream_id: u16,
        codec: VideoCodec,
        label: Option<&str>,
    ) -> Result<(), i32> {
        self.close_network_video(stream_id);
        let label = label.filter(|l| !l.is_empty()).unwrap_or(tr::network_video());
        let video = video::NetworkVideo::open(stream_id, codec, label.into(), &self.shared)
            .map_err(|_| -1)?;
        self.state.lock().video.insert(stream_id, video);
        Ok(())
    }

    pub fn discard_video(&self, keep: Option<u32>) {
        if let Some(video) = self.state.lock().video.get(&0) {
            video.discard(keep.unwrap_or_default());
        }
    }

    pub fn take_video_metrics(&self) -> (u64, u64) {
        let state = self.state.lock();
        state.video.get(&0).map_or((0, 0), |v| v.take_metrics())
    }

    pub fn push_network_video_au(
        &self,
        stream_id: u16,
        codec: VideoCodec,
        data: &[u8],
        pts_us: u64,
        frame_tag: u64,
        is_idr: bool,
    ) -> Result<(), i32> {
        if data.is_empty() {
            return Err(-1);
        }
        let state = self.state.lock();
        let video = state.video.get(&stream_id).ok_or(-2)?;
        if video.push(codec, data, pts_us, frame_tag, is_idr) {
            Ok(())
        } else {
            Err(-3)
        }
    }

    pub fn close_network_video(&self, stream_id: u16) {
        // Join the decoder outside the lock. It may be delivering a frame.
        let closed = self.state.lock().video.remove(&stream_id);
        drop(closed);
        self.shared.reset_slot(stream_id);
    }

    /// Encodes a real keyframe with Media Foundation for end-to-end tests.
    pub fn encode_synthetic_annex_b_for_test(
        codec: VideoCodec,
        width: u32,
        height: u32,
    ) -> Result<Vec<u8>, i32> {
        synthetic::encode(codec, width, height).map_err(|error| error.code().0)
    }

    pub fn audio_snapshot(&self) -> AudioSnapshot {
        self.audio.snapshot()
    }

    pub fn start_network_audio(
        &self,
        pcm: bool,
        stream_id: u16,
        sample_rate: u32,
        channels: u8,
        frame_duration_ms: u16,
    ) -> Result<(), i32> {
        self.audio
            .start(pcm, stream_id, sample_rate, channels, frame_duration_ms)
    }

    pub fn push_network_audio_packet(
        &self,
        pcm: bool,
        stream_id: u16,
        seq: u16,
        timestamp_us: u64,
        data: &[u8],
    ) -> Result<i32, i32> {
        if data.is_empty() {
            return Err(-1);
        }
        self.audio.push(pcm, stream_id, seq, timestamp_us, data)
    }

    pub fn stop_network_audio(&self) {
        self.audio.stop();
    }

    pub fn set_network_audio_extra_buffer_ms(&self, extra_ms: f64) {
        self.audio.set_extra_ms(extra_ms);
    }

    pub fn network_audio_clock_snapshot(&self) -> AudioClockObservation {
        self.audio.clock()
    }

    /// Monotonic nanoseconds on the clock used for audio and display receipts.
    pub fn mach_now_ns() -> u64 {
        now_ns()
    }

    pub fn set_audio_muted(&self, muted: bool) {
        self.audio.prefs(|p| p.muted = muted);
    }

    pub fn toggle_audio_muted(&self) {
        self.audio.prefs(|p| p.muted = !p.muted);
    }

    pub fn set_audio_volume(&self, volume: f32) {
        self.audio.prefs(|p| p.volume = volume.clamp(0.0, 1.0));
    }

    // Input selection belongs to capture cards.
    pub fn set_audio_input_auto(&self) {}
    pub fn set_audio_input_off(&self) {}
    pub fn set_audio_input_device(&self, _uid: &str) {}
    pub fn retry_audio_permission(&self) {}

    pub fn set_audio_output_default(&self) {
        self.audio.set_output(None);
    }

    pub fn set_audio_output_device(&self, uid: &str) {
        self.audio.set_output(Some(uid.to_owned()));
    }

    pub fn set_audio_mute_when_inactive(&self, enabled: bool) {
        self.audio.prefs(|p| p.mute_when_inactive = enabled);
    }

    pub fn refresh_audio_devices(&self) {
        self.audio.refresh_devices();
    }

    pub fn set_window_active(&self, active: bool) {
        self.audio.prefs(|p| p.window_active = active);
    }

    pub fn set_cursor_hidden(&self, hidden: bool) {
        input::set_cursor_hidden(hidden);
    }

    pub fn set_key_capture(&self, active: bool, forward_system_shortcuts: bool) {
        self.state
            .lock()
            .keyboard
            .set(&self.shared, active, forward_system_shortcuts);
    }

    /// Moves only for copies made while the session had access, focused or
    /// not, and for its own writes.
    pub fn clipboard_change_count() -> i64 {
        clipboard::change_count()
    }

    /// Every copy raises the change count at once, so none is ever pending.
    pub fn clipboard_pending() -> Option<i64> {
        None
    }

    /// For desktop sync. Nothing while access is `Off`.
    pub fn clipboard_read_text() -> super::ClipboardText {
        clipboard::sync_read_text()
    }

    /// For desktop sync. Fails while access is `Off`.
    pub fn clipboard_write_string(text: &str) -> bool {
        clipboard::sync_write_text(text)
    }

    /// For something the user does on this computer, such as copying from a
    /// terminal. Works without a session. Desktop sync must never use it.
    pub fn local_clipboard_read_string() -> Option<String> {
        clipboard::read_text()
    }

    /// See `local_clipboard_read_string`. False if the copy failed.
    pub fn local_clipboard_write_string(text: &str) -> bool {
        clipboard::write_text(text)
    }

    /// Whether text on the clipboard can be read and written here.
    pub fn clipboard_supported() -> bool {
        true
    }

    /// Repeating the current access changes nothing.
    pub fn clipboard_set_access(access: super::ClipboardAccess) {
        clipboard::set_access(access);
    }

    /// Independent of `clipboard_supported`, which covers text.
    pub fn clipboard_image_supported() -> bool {
        clipboard::image_supported()
    }

    /// Takes the raw bytes. Nothing if the clipboard also has text or files.
    pub fn clipboard_read_image() -> Option<super::PendingImage> {
        clipboard::read_image()
    }

    /// Verifies and converts. Slow, so call it on a worker.
    pub fn clipboard_prepare_image(image: EncodedImage) -> Result<PreparedImage, ImageError> {
        clipboard::prepare_image(image)
    }

    /// Writes only while the change count is still `expected`, and returns
    /// the new one. Otherwise a newer copy stays on the clipboard.
    pub fn clipboard_write_image(image: PreparedImage, expected: i64) -> Option<i64> {
        clipboard::write_image(image, expected)
    }

    pub fn clipboard_read_file_paths() -> Option<Vec<std::path::PathBuf>> {
        clipboard::read_file_paths()
    }

    pub fn clipboard_write_file_paths(paths: &[std::path::PathBuf]) -> bool {
        clipboard::write_file_paths(paths)
    }
}

impl Drop for NativeBridge {
    fn drop(&mut self) {
        input::set_cursor_hidden(false);
        self.audio.stop();
    }
}
