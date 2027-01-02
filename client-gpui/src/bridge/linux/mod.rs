//! Linux adapter: OpenH264 software decoding drawn as GPUI images and
//! playback through PulseAudio or PipeWire. The session window handles
//! keyboard and pointer events. Clipboard sync supports plain text and PNG images.

use deskpane_i18n as tr;
mod audio;
pub mod display;
mod picker;
mod video;

use std::{collections::HashMap, sync::Arc};

use async_channel::Receiver;
use deskpane_host::clipboard_image::{EncodedImage, ImageError};
use deskpane_protocol::VideoCodec;
use gpui_kit::RenderImage;
use parking_lot::Mutex;

use super::*;
use deskpane_host::linux::clipboard::{Clipboard, TextPermission, TextRead};

// The control window owns at most one active desktop grant. The controller
// supplies the focus, session, control and clipboard preference decisions.
enum SessionClipboard {
    Off,
    Unavailable,
    Open(Clipboard),
}

static CLIPBOARD: Mutex<SessionClipboard> = Mutex::new(SessionClipboard::Off);

/// One decoded picture in BGRA, ready for GPUI's image atlas.
pub type PixelBuffer = Arc<RenderImage>;
pub struct SendablePixelBuffer(pub PixelBuffer);

/// An image in the form that the local clipboard takes.
pub type PreparedImage = EncodedImage;

/// `CLOCK_MONOTONIC` in nanoseconds, the clock of frame and audio receipts.
fn now_ns() -> u64 {
    let mut now = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: a valid pointer to a timespec. CLOCK_MONOTONIC always exists.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut now) };
    now.tv_sec as u64 * 1_000_000_000 + now.tv_nsec as u64
}

pub struct NativeBridge {
    shared: Arc<SharedBridgeState>,
    video: Mutex<HashMap<u16, video::NetworkVideo>>,
    audio: audio::Player,
}

impl NativeBridge {
    pub fn supports_hevc_444_decode() -> bool {
        false
    }

    pub(super) fn with_devices<const DEVICES: bool>() -> (
        Self,
        Arc<SharedBridgeState>,
        Receiver<()>,
        Receiver<BridgeEvent>,
    ) {
        let (shared, frames, events) = SharedBridgeState::create();
        (
            Self {
                shared: shared.clone(),
                video: Mutex::default(),
                audio: audio::Player::with_devices(DEVICES),
            },
            shared,
            frames,
            events,
        )
    }

    /// Codecs to offer a Host, in order of preference.
    pub fn supported_codecs(&self) -> Vec<VideoCodec> {
        video::supported()
    }

    // Capture cards are not supported on Linux.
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
        let label = label
            .filter(|l| !l.is_empty())
            .unwrap_or(tr::network_video());
        let video = video::NetworkVideo::open(stream_id, codec, label.into(), &self.shared)
            .map_err(|_| -1)?;
        self.video.lock().insert(stream_id, video);
        Ok(())
    }

    pub fn discard_video(&self, keep: Option<u32>) {
        if let Some(video) = self.video.lock().get(&0) {
            video.discard(keep.unwrap_or_default());
        }
    }

    pub fn take_video_metrics(&self) -> DecoderMetrics {
        self.video
            .lock()
            .get(&0)
            .map_or_else(DecoderMetrics::default, |v| v.take_metrics())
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
        let video = self.video.lock();
        let video = video.get(&stream_id).ok_or(-2)?;
        if video.push(codec, data, pts_us, frame_tag, is_idr) {
            self.shared.note_video_au_submitted(stream_id);
            Ok(())
        } else {
            Err(-3)
        }
    }

    pub fn close_network_video(&self, stream_id: u16) {
        // Join the decoder outside the lock. It may be delivering a frame.
        let closed = self.video.lock().remove(&stream_id);
        drop(closed);
        self.shared.reset_slot(stream_id);
    }

    /// Encodes a real H.264 keyframe with OpenH264 for end-to-end tests.
    pub fn encode_synthetic_annex_b_for_test(
        codec: VideoCodec,
        width: u32,
        height: u32,
    ) -> Result<Vec<u8>, i32> {
        video::encode_synthetic(codec, width, height)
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

    pub fn shared(&self) -> &Arc<SharedBridgeState> {
        &self.shared
    }

    pub fn stop_network_audio(&self) {
        self.audio.stop();
    }

    pub fn start_stream_audio(
        &self,
        _pcm: bool,
        _stream_id: u16,
        _sample_rate: u32,
        _channels: u8,
        _frame_duration_ms: u16,
    ) -> Result<(), i32> {
        Err(-1)
    }

    pub fn push_stream_audio_packet(
        &self,
        _pcm: bool,
        _stream_id: u16,
        _seq: u16,
        _timestamp_us: u64,
        _data: &[u8],
    ) -> Result<i32, i32> {
        Err(-1)
    }

    pub fn stop_stream_audio(&self, _stream_id: u16) {}

    pub fn set_stream_audio_muted(&self, _stream_id: u16, _muted: bool) {}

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

    // This backend plays to the system default output only.
    pub fn set_audio_output_default(&self) {}
    pub fn set_audio_output_device(&self, _uid: &str) {}

    pub fn set_audio_mute_when_inactive(&self, enabled: bool) {
        self.audio.prefs(|p| p.mute_when_inactive = enabled);
    }

    pub fn refresh_audio_devices(&self) {
        self.audio.refresh_devices();
    }

    pub fn set_window_active(&self, active: bool) {
        self.audio.prefs(|p| p.window_active = active);
    }
    pub fn set_cursor_hidden(&self, hidden: bool, _generation: u64) {
        gpui_linux::set_stream_cursor_hidden(hidden);
    }
    pub fn set_key_capture(&self, _active: bool, _system_shortcuts: bool) {}
    pub fn clipboard_change_count() -> i64 {
        match &*CLIPBOARD.lock() {
            SessionClipboard::Open(c) => c.count(),
            _ => 0,
        }
    }
    /// The change count that a copy will have once it can be read, if there is
    /// one that `clipboard_change_count` does not cover yet.
    pub fn clipboard_pending() -> Option<i64> {
        match &*CLIPBOARD.lock() {
            SessionClipboard::Open(c) => c.pending_count(),
            SessionClipboard::Off => None,
            SessionClipboard::Unavailable => Some(i64::MIN),
        }
    }
    pub fn clipboard_read_text() -> super::ClipboardText {
        let Some(session) = CLIPBOARD.try_lock() else {
            return ClipboardText::Busy;
        };
        let state = match &*session {
            SessionClipboard::Off => return ClipboardText::None,
            SessionClipboard::Unavailable => return ClipboardText::Busy,
            SessionClipboard::Open(c) => c.read_text(),
        };
        match state {
            TextRead::None => ClipboardText::None,
            TextRead::Revoked => ClipboardText::Revoked,
            TextRead::Busy => ClipboardText::Busy,
            TextRead::TooLarge => ClipboardText::TooLarge,
            TextRead::Text(text) => ClipboardText::Text(text),
        }
    }
    pub fn clipboard_write_string(text: &str) -> bool {
        matches!(&*CLIPBOARD.lock(), SessionClipboard::Open(c) if c.write(text))
    }

    /// For something the user does on this computer, such as copying from a
    /// terminal. Works without a session. Desktop sync must never use it.
    pub fn local_clipboard_read_string() -> Option<String> {
        gpui_linux::local_clipboard_text()
    }

    /// See `local_clipboard_read_string`. False if the copy failed.
    pub fn local_clipboard_write_string(text: &str) -> bool {
        gpui_linux::copy_local_text(text)
    }

    /// Whether text on the clipboard can be read and written here.
    pub fn clipboard_supported() -> bool {
        Clipboard::supported()
    }

    pub fn clipboard_set_access(access: ClipboardAccess) {
        Self::set_session_access(access, Clipboard::session);
    }

    pub(crate) fn clipboard_set_client_access(
        access: ClipboardAccess,
        permissions: Option<tokio::sync::watch::Receiver<TextPermission>>,
    ) {
        Self::set_session_access(access, |paused| {
            permissions.and_then(|rx| Clipboard::client_session(paused, rx))
        });
    }

    fn set_session_access(access: ClipboardAccess, open: impl FnOnce(bool) -> Option<Clipboard>) {
        let mut clipboard = CLIPBOARD.lock();
        if access == ClipboardAccess::Off {
            *clipboard = SessionClipboard::Off;
            return;
        }
        let paused = access == ClipboardAccess::Paused;
        if let SessionClipboard::Open(current) = &mut *clipboard {
            current.set_paused(paused);
        } else {
            *clipboard = open(paused)
                .map_or(SessionClipboard::Unavailable, SessionClipboard::Open);
        }
    }

    /// Independent of `clipboard_supported`, which covers text.
    pub fn clipboard_image_supported() -> bool {
        Clipboard::supported()
    }

    /// Takes the raw bytes. Nothing if the clipboard also has text or files.
    pub fn clipboard_read_image() -> Result<Option<super::PendingImage>, super::Unreadable> {
        let session = CLIPBOARD.try_lock().ok_or(Unreadable)?;
        match &*session {
            SessionClipboard::Off => Ok(None),
            SessionClipboard::Unavailable => Err(Unreadable),
            SessionClipboard::Open(c) => Ok(c.png().map_err(|_| Unreadable)?.map(|bytes| {
                Box::new(move || deskpane_host::clipboard_image::ClipboardImage::from_png(&bytes))
                    as PendingImage
            })),
        }
    }

    /// Verifies and converts. Slow, so call it on a worker.
    pub fn clipboard_prepare_image(image: EncodedImage) -> Result<PreparedImage, ImageError> {
        image.decode()?;
        Ok(image)
    }

    /// Writes only while the change count is still `expected`, and returns
    /// the new one. Otherwise a newer copy stays on the clipboard.
    pub fn clipboard_write_image(image: PreparedImage, expected: i64) -> Option<i64> {
        match &*CLIPBOARD.try_lock()? {
            SessionClipboard::Open(c) => c.write_png(&image, expected),
            _ => None,
        }
    }

    pub fn clipboard_read_file_paths() -> Option<Vec<std::path::PathBuf>> {
        None
    }
    pub fn clipboard_write_file_paths(_paths: &[std::path::PathBuf]) -> bool {
        false
    }
    pub fn pick_local_paths(
        directories: bool,
        multiple: bool,
        title: &str,
    ) -> Vec<std::path::PathBuf> {
        picker::pick(directories, multiple, title)
    }
}

impl Drop for NativeBridge {
    fn drop(&mut self) {
        *CLIPBOARD.lock() = SessionClipboard::Off;
        self.audio.stop();
    }
}

/// In a private display, focus the window, move inside it twice, then leave.
/// Run separately for X11 and Wayland with --ignored --test-threads=1.
#[test]
#[ignore = "requires a private display with synthetic pointer input"]
fn isolated_stream_cursor() {
    use gpui::{
        AppContext, Context, InteractiveElement, IntoElement, Render, Styled, Window,
        WindowOptions, div,
    };
    use std::{cell::Cell, rc::Rc};

    struct Fixture {
        bridge: NativeBridge,
        hidden: bool,
        completed: Rc<Cell<bool>>,
    }

    impl Render for Fixture {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            div()
                .size_full()
                .on_mouse_move(cx.listener(|this, _, window, cx| {
                    if !window.is_window_active() {
                        return;
                    }
                    if this.hidden {
                        assert!(!cx.is_cursor_visible(), "motion revealed the stream cursor");
                        this.bridge.set_cursor_hidden(false, 0);
                        assert!(cx.is_cursor_visible(), "switch to LocalSynced");
                        this.completed.set(true);
                    }
                    this.bridge.set_cursor_hidden(true, 0);
                    assert!(!cx.is_cursor_visible(), "RemoteOnly");
                    this.hidden = true;
                }))
                .on_mouse_exit(cx.listener(|this, _, _, cx| {
                    assert!(cx.is_cursor_visible(), "leaving must restore the pointer");
                    assert!(this.completed.get());
                    cx.quit();
                }))
        }
    }

    let completed = Rc::new(Cell::new(false));
    let finished = completed.clone();
    gpui_kit::application().run(move |cx| {
        let options = WindowOptions {
            window_bounds: Some(gpui::WindowBounds::centered(
                None,
                gpui::size(gpui::px(540.), gpui::px(360.)),
                cx,
            )),
            ..Default::default()
        };
        let opening = cx.open_window(options, move |_, cx| {
            cx.new(|_| Fixture {
                bridge: NativeBridge::decode_only().0,
                hidden: false,
                completed,
            })
        });
        cx.spawn(async move |_| {
            opening.await.unwrap();
        })
        .detach();
    });
    assert!(finished.get());
}

#[cfg(test)]
mod cursor_tests;
