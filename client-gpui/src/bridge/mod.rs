use deskpane_i18n as tr;
mod audio_preferences;

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::Instant;

use async_channel::{Receiver, Sender};
use deskpane_protocol::KeyCode;
use parking_lot::{Mutex, RwLock};
use serde::Deserialize;

use crate::sync::{AudioClockObservation, MAX_PACED_VIDEO_FRAMES};

// One native adapter per platform. Each provides `NativeBridge` (capture,
// decode, audio, keyboard capture, cursor, clipboard and clock), `PixelBuffer`
// and the GPUI glue in `display`. Everything above this module is shared.
#[cfg(not(target_os = "macos"))]
pub mod annexb;
#[cfg(any(windows, target_os = "linux"))]
mod playout;
#[cfg(test)]
mod still;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
use macos as native;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
use windows as native;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
use linux as native;
#[cfg(not(any(target_os = "macos", windows, target_os = "linux")))]
mod headless;
#[cfg(not(any(target_os = "macos", windows, target_os = "linux")))]
use headless as native;

pub use native::{NativeBridge, PixelBuffer, PreparedImage, SendablePixelBuffer, display};

pub(crate) type SurfaceTrace = Arc<dyn Fn(display::SurfaceEvent) + Send + Sync>;

/// The view owns the registration for its current buffer. A renderer takes
/// only the callback, so an in-flight drawable cannot pin a reused address.
pub(crate) struct WindowSurface {
    id: usize,
    trace: SurfaceTrace,
}

static WINDOW_SURFACES: Mutex<Vec<std::sync::Weak<WindowSurface>>> = Mutex::new(Vec::new());

impl WindowSurface {
    pub(crate) fn watch(id: usize, trace: SurfaceTrace) -> Arc<Self> {
        #[cfg(target_os = "macos")]
        gpui_apple::metal_renderer::WINDOW_TRACE.get_or_init(|| Self::lookup);
        #[cfg(windows)]
        gpui_d3d11::video::WINDOW_TRACE.get_or_init(|| Self::lookup);
        let surface = Arc::new(Self { id, trace });
        let mut windows = WINDOW_SURFACES.lock();
        windows.retain(|w| w.strong_count() != 0);
        windows.push(Arc::downgrade(&surface));
        surface
    }

    // Other renderers have no per-window presentation hook yet.
    #[cfg_attr(not(any(target_os = "macos", windows, test)), allow(dead_code))]
    pub(crate) fn lookup(id: usize) -> Option<SurfaceTrace> {
        WINDOW_SURFACES.lock().iter().rev().filter_map(std::sync::Weak::upgrade)
            .find(|s| s.id == id).map(|s| s.trace.clone())
    }
}

#[cfg(any(target_os = "macos", windows, target_os = "linux"))]
impl NativeBridge {
    // Choose before AppController reads preferences or reconciles standby
    // preview. A test child runs the same library test executable.
    pub fn new() -> (Self, Arc<SharedBridgeState>, Receiver<()>, Receiver<BridgeEvent>) {
        Self::with_devices::<{ !cfg!(test) }>()
    }

    /// Integration tests link the ordinary library. Keep packet decoding and
    /// frame callbacks, but never discover, watch or open local media devices.
    pub fn decode_only() -> (Self, Arc<SharedBridgeState>, Receiver<()>, Receiver<BridgeEvent>) {
        Self::with_devices::<false>()
    }
}

/// What the session may do with the local clipboard right now.
///
/// While `Off`, the shared controller does not touch the clipboard, and the
/// platform refuses as well: reads return nothing and writes fail. Entering
/// `Off` drops everything that was read.
///
/// This only governs desktop sync. What the user copies or pastes on this
/// computer goes through `local_clipboard_read_string` and its counterpart.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum ClipboardAccess {
    /// No session, no permission or no control. What is on the clipboard when
    /// access starts again is the new baseline, never news.
    #[default]
    Off,
    /// Still permitted, but the window lost focus. Where the clipboard stays
    /// available, sync continues: people switch to another window to paste
    /// what they just copied. Otherwise a copy made meanwhile must raise the
    /// change count on return, and an unchanged clipboard must not.
    Paused,
    Active,
}

/// What desktop sync finds when it looks for text at the current change count.
///
/// Reading must not hold up the UI thread. Where text arrives asynchronously,
/// it is `Busy` until it is there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClipboardText {
    /// All of it, unaltered. The shared controller checks the size as well.
    Text(String),
    /// Certainly no text that could be shared, such as only an image or
    /// files, or no access.
    None,
    /// The original permission ended. This copy cannot be retried.
    #[cfg(target_os = "linux")]
    Revoked,
    /// Certainly text, but longer than `MAX_CLIPBOARD_TEXT_BYTES` in UTF-8.
    /// Transferring the rest of it is not necessary. Such a copy raises the
    /// change count once, like any other.
    TooLarge,
    /// Cannot tell yet: another program holds the clipboard, or its owner has
    /// not answered. The controller asks again at the same change count.
    ///
    /// Where the change count moves only after a copy was read, there is
    /// nothing to ask for yet. Such a platform names the count that the copy
    /// will have in `clipboard_pending`, from the moment it knows of the copy
    /// until the count moves. A copy that replaces it gets a higher number.
    /// Otherwise the previous copy would seem to be the newest one.
    Busy,
}

impl ClipboardText {
    /// For platforms that get the whole text anyway.
    pub fn from_read(text: Option<String>) -> Self {
        match text {
            Some(text) if text.len() > deskpane_protocol::MAX_CLIPBOARD_TEXT_BYTES => Self::TooLarge,
            Some(text) => Self::Text(text),
            None => Self::None,
        }
    }
}

/// Something is on the clipboard that could be an image, but reading it failed.
/// Not the same as no image: the user copied something that has to be read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Unreadable;

/// Bytes taken from the clipboard. Call it on a worker to get the pixels.
pub type PendingImage = Box<
    dyn FnOnce() -> Result<
            deskpane_host::clipboard_image::ClipboardImage,
            deskpane_host::clipboard_image::ImageError,
        > + Send,
>;

pub struct IncomingFrame {
    pub stream_id: u16,
    pub pixel_buffer: SendablePixelBuffer,
    pub sequence: u64,
    pub width: u32,
    pub height: u32,
    pub pixel_format: u32,
    pub has_iosurface: bool,
    pub capture_host_time_ns: u64,
    /// Unwrapped 64-bit Host QPC microsecond timestamp (`0` = unknown/unavailable).
    pub pts_us: u64,
    pub received_at: Instant,
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct VideoDeviceInfo {
    pub id: String,
    pub name: String,
    pub supports4_k60_nv12: Option<bool>,
    #[serde(default)]
    pub is_test_pattern: bool,
    #[serde(default)]
    pub is_external: bool,
    #[serde(default)]
    pub kind: String,
    pub model_id: Option<String>,
    pub manufacturer: Option<String>,
}

impl VideoDeviceInfo {
    pub fn display_name(&self) -> &str {
        if self.is_test_pattern { tr::test_pattern() } else { &self.name }
    }
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct VideoSignalSnapshot {
    #[serde(default)]
    pub stream_id: u16,
    pub kind: String,
    pub device_id: Option<String>,
    pub device_name: Option<String>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub fps: Option<f64>,
    pub pixel_format: Option<String>,
    pub reason: Option<String>,
    #[serde(default)]
    pub description: String,
}

#[derive(Debug, Clone, Deserialize, Default, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AudioDeviceInfo {
    pub id: u32,
    pub uid: String,
    pub name: String,
    pub manufacturer: String,
    pub transport: String,
    pub input_channels: i32,
    pub output_channels: i32,
    pub nominal_sample_rate: f64,
}

#[derive(Debug, Clone, Deserialize, Default, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AudioTelemetryInfo {
    pub input_sample_rate: f64,
    pub output_sample_rate: f64,
    pub input_buffer_frames: u32,
    pub output_buffer_frames: u32,
    pub estimated_total_latency_ms: f64,
    #[serde(rename = "inputPeakDBFS")]
    pub input_peak_dbfs: f64,
    #[serde(rename = "outputPeakDBFS")]
    pub output_peak_dbfs: f64,
    pub has_active_input_signal: bool,
    pub input_frames_written: u64,
    pub output_frames_read: u64,
    pub underrun_count: u64,
    pub overrun_count: u64,
    #[serde(rename = "driftCorrectionPPM")]
    pub drift_correction_ppm: f64,
    pub last_input_render_error: i32,
}

#[derive(Debug, Clone, Deserialize, Default, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct NetworkAudioTelemetryInfo {
    pub stream_id: u16,
    pub sample_rate: f64,
    pub channels: i32,
    pub frame_duration_ms: i32,
    pub rx_packets: u64,
    pub decoded_packets: u64,
    pub decode_errors: u64,
    pub lost_packets: u64,
    pub out_of_order_packets: u64,
    pub rx_packets_per_sec: f64,
    pub rx_bitrate_kbps: f64,
}

#[derive(Debug, Clone, Deserialize, Default, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AudioSnapshot {
    #[serde(default)]
    pub source_kind: String,
    #[serde(default)]
    pub state_kind: String,
    #[serde(default)]
    pub status_description: String,
    #[serde(default)]
    pub is_running: bool,
    #[serde(default)]
    pub is_permission_denied: bool,
    #[serde(default)]
    pub effective_muted: bool,
    pub input_device_name: Option<String>,
    pub output_device_name: Option<String>,
    #[serde(default)]
    pub active_output_is_monitor: bool,
    #[serde(default)]
    pub is_muted_pref: bool,
    #[serde(default)]
    pub volume: f32,
    #[serde(default)]
    pub mute_when_window_inactive: bool,
    #[serde(default)]
    pub input_selection_mode: String,
    pub input_selection_uid: Option<String>,
    #[serde(default)]
    pub output_selection_mode: String,
    pub output_selection_uid: Option<String>,
    pub default_output_device_id: Option<u32>,
    #[serde(default)]
    pub inputs: Vec<AudioDeviceInfo>,
    #[serde(default)]
    pub outputs: Vec<AudioDeviceInfo>,
    pub telemetry: Option<AudioTelemetryInfo>,
    #[serde(default)]
    pub network_audio: Option<NetworkAudioTelemetryInfo>,
}

/// Interleaved 16-bit samples to floats. Returns stereo frames, or nothing for a
/// packet that is not exactly the negotiated 5 ms.
#[cfg(any(windows, target_os = "linux", test))]
fn unpack_s16le(data: &[u8], out: &mut [f32]) -> Option<usize> {
    if data.len() != 960 || out.len() < 480 {
        return None;
    }
    for (sample, &raw) in out.iter_mut().zip(data.as_chunks::<2>().0) {
        *sample = f32::from(i16::from_le_bytes(raw)) / 32768.0;
    }
    Some(240)
}

#[test]
fn every_s16_sample_survives_unpacking() {
    let all: Vec<i16> = (i16::MIN..=i16::MAX).chain(std::iter::repeat_n(0, 224)).collect();
    for samples in all.as_chunks::<480>().0 {
        let bytes: Vec<u8> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
        let mut out = [0.0; 480];
        assert_eq!(unpack_s16le(&bytes, &mut out), Some(240));
        assert!(out.iter().zip(samples).all(|(f, s)| (f * 32768.0) as i16 == *s));
        assert_eq!(unpack_s16le(&bytes[1..], &mut out), None);
    }
}

impl AudioSnapshot {
    pub fn is_network_audio(&self) -> bool {
        matches!(self.source_kind.as_str(), "network_opus" | "network_pcm")
    }

    /// Formats a concise audio status string including real-time dBFS, latency, HDMI silence warning,
    /// and DisplayPort/HDMI monitor output marker.
    pub fn summary(&self) -> String {
        if self.is_network_audio() {
            let detail = self.detail();
            return if self.state_kind == "error" {
                tr::network_audio_error(&detail)
            } else {
                tr::network_audio_detail(&detail)
            };
        }

        if !self.is_running {
            return match self.state_kind.as_str() {
                "off" => tr::audio_off().to_string(),
                "paused_non_capture" => tr::audio_paused_other_source().to_string(),
                "awaiting_permission" => tr::audio_awaiting_permission().to_string(),
                "permission_denied" => tr::audio_permission_denied().to_string(),
                "waiting_input" => tr::audio_waiting_input(self.input_device_name.as_deref().unwrap_or(tr::capture_card())),
                "waiting_output" => tr::audio_waiting_output(self.output_device_name.as_deref().unwrap_or(tr::system_default())),
                "error" => tr::capture_audio_failed().into(),
                _ => tr::audio_idle().to_string(),
            };
        }
        let in_name = self.input_device_name.as_deref().unwrap_or(tr::capture_card());
        let out_name = self.output_device_name.as_deref().unwrap_or(tr::output());
        let monitor_tag = if self.active_output_is_monitor {
            tr::monitor_tag()
        } else {
            ""
        };
        if self.effective_muted {
            return tr::audio_muted_route(in_name, out_name, monitor_tag);
        }
        if let Some(t) = &self.telemetry {
            if t.input_frames_written > 0 {
                let db = t.input_peak_dbfs.round() as i32;
                if !t.has_active_input_signal {
                    return tr::audio_hdmi_silent(in_name, db, out_name, monitor_tag);
                }
                return format!("{in_name} ({db} dB) → {out_name}{monitor_tag}");
            }
        }
        format!("{in_name} → {out_name}{monitor_tag}")
    }

    /// Formats a concise audio detail string for rows/sections that already display a
    /// network-audio label on the left, omitting the redundant prefix.
    pub fn detail(&self) -> String {
        if self.is_network_audio() {
            let codec = if self.source_kind == "network_pcm" { "PCM" } else { "Opus" };
            if !self.is_running {
                return match self.state_kind.as_str() {
                    "waiting_output" => tr::codec_waiting_output(codec),
                    "error" => tr::playback_failed().into(),
                    _ => tr::codec_starting(codec),
                };
            }
            if self.effective_muted {
                return tr::codec_muted(codec);
            }
            if let Some(t) = &self.telemetry {
                let db = if t.output_frames_read > 0 {
                    t.output_peak_dbfs.round() as i32
                } else {
                    t.input_peak_dbfs.round() as i32
                };
                let lat_ms = t.estimated_total_latency_ms.max(0.0).round() as u32;
                return format!("{codec} 48kHz · {db} dB · {lat_ms} ms");
            }
            return tr::codec_ready(codec);
        }
        self.summary()
    }

    pub fn hdmi_silence_warning(&self) -> Option<&'static str> {
        if self.is_network_audio() || !self.is_running || self.effective_muted {
            return None;
        }
        let t = self.telemetry.as_ref()?;
        if t.input_frames_written > 0 && !t.has_active_input_signal {
            Some(tr::hdmi_silence_warning())
        } else {
            None
        }
    }

    pub fn monitor_output_warning(&self) -> Option<&'static str> {
        if self.is_running && self.active_output_is_monitor {
            Some(tr::monitor_output_warning())
        } else {
            None
        }
    }
}

#[derive(Debug, Clone)]
pub struct RawKeyEvent {
    pub captured: Instant,
    /// Physical key, already translated from the native key code.
    pub key: KeyCode,
    pub pressed: bool,
    pub is_repeat: bool,
    pub modifier_bits: u32,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NetworkNeedIdrEvent {
    #[serde(default)]
    pub stream_id: u16,
    pub reason: String,
}

#[derive(Debug, Clone)]
pub enum BridgeEvent {
    VideoSignal(VideoSignalSnapshot),
    VideoDevices(Vec<VideoDeviceInfo>),
    AudioSnapshot(AudioSnapshot),
    LocalShortcut(String),
    WindowEvent(String),
    RawKey(RawKeyEvent),
    NetworkNeedIdr(NetworkNeedIdrEvent),
}

/// Native decoder counters since open, plus the peak since the last read.
/// Queue-full rejections are already included in drops.
#[derive(Clone, Copy, Debug, Default)]
pub struct DecoderMetrics {
    pub drops: u64,
    pub queue_full: u64,
    pub peak_us: u64,
}

#[derive(Default)]
pub struct FrameSlotState {
    pub decoded_ltr: Option<(u32, u16)>,
    /// Bounded FIFO of recently decoded frames (capped at `MAX_PACED_VIDEO_FRAMES`).
    /// Game mode drains to the newest frame immediately; Media mode feeds them into `VideoPacingQueue`.
    pub pending: VecDeque<IncomingFrame>,
    pub submitted_frames: u64,
    pub received_frames: u64,
    pub dropped_frames: u64,
    pub capture_fps: f64,
    fps_window_start: Option<Instant>,
    fps_window_count: u64,
}

pub struct SharedBridgeState {
    /// Per-`stream_id` latest-frame slot map (`0` = primary display / capture card; `1..N` = M4 per-window).
    pub slots: RwLock<HashMap<u16, Arc<Mutex<FrameSlotState>>>>,
    pub frame_wakeup_tx: Sender<()>,
    pub event_tx: Sender<BridgeEvent>,
    /// Native cursor restore recorded synchronously by the macOS event
    /// callback, before the async bridge-event task runs. GPUI pointer
    /// handlers consume it first, so a move dispatched after the restore
    /// (including a direct re-entry with no intervening exit) sees the
    /// restore boundary in event order.
    pub cursor_restore_pending: Mutex<Option<u64>>,
}

impl SharedBridgeState {
    pub fn slot_for(&self, stream_id: u16) -> Arc<Mutex<FrameSlotState>> {
        if let Some(existing) = self.slots.read().get(&stream_id) {
            return existing.clone();
        }
        let mut map = self.slots.write();
        map.entry(stream_id)
            .or_insert_with(|| Arc::new(Mutex::new(FrameSlotState::default())))
            .clone()
    }

    pub fn primary_slot(&self) -> Arc<Mutex<FrameSlotState>> {
        self.slot_for(0)
    }

    /// Record a native cursor restore synchronously from the event callback.
    /// The async `BridgeEvent` still follows as a fallback; consuming the
    /// pending value first makes the later copy a no-op via generation.
    pub fn note_cursor_restore(&self, generation: u64) {
        *self.cursor_restore_pending.lock() = Some(generation);
    }

    pub fn take_pending_cursor_restore(&self) -> Option<u64> {
        self.cursor_restore_pending.lock().take()
    }

    /// Shared state plus the wakeup and event receivers the controller polls.
    fn create() -> (Arc<Self>, Receiver<()>, Receiver<BridgeEvent>) {
        let (frame_wakeup_tx, frame_wakeup_rx) = async_channel::bounded::<()>(1);
        let (event_tx, event_rx) = async_channel::unbounded();
        let mut initial_slots = HashMap::new();
        initial_slots.insert(0u16, Arc::new(Mutex::new(FrameSlotState::default())));
        let shared = Arc::new(Self {
            slots: RwLock::new(initial_slots),
            frame_wakeup_tx,
            event_tx,
            cursor_restore_pending: Mutex::new(None),
        });
        (shared, frame_wakeup_rx, event_rx)
    }

    /// Forgets queued frames when a source starts, stops or changes.
    fn reset_slot(&self, stream_id: u16) {
        let slot_arc = self.slot_for(stream_id);
        let mut slot = slot_arc.lock();
        slot.pending.clear();
        slot.fps_window_start = None;
        slot.fps_window_count = 0;
        slot.capture_fps = 0.0;
    }

    /// Records one access unit accepted into the local video decoder.
    #[cfg_attr(not(any(target_os = "macos", windows, target_os = "linux")), allow(dead_code))]
    pub fn note_video_au_submitted(&self, stream_id: u16) {
        let slot_arc = self.slot_for(stream_id);
        let mut state = slot_arc.lock();
        state.submitted_frames = state.submitted_frames.wrapping_add(1);
    }

    /// Queues one decoded frame, dropping the oldest when the queue is full.
    #[cfg_attr(not(any(target_os = "macos", windows, target_os = "linux")), allow(dead_code))]
    fn push_frame(&self, frame: IncomingFrame) {
        let now = frame.received_at;
        let sequence = frame.sequence;
        let slot_arc = self.slot_for(frame.stream_id);
        let dropped_frame = {
            let mut state = slot_arc.lock();
            state.received_frames = state.received_frames.wrapping_add(1);
            match state.fps_window_start {
                None => {
                    state.fps_window_start = Some(now);
                    state.fps_window_count = 1;
                }
                Some(start) => {
                    state.fps_window_count += 1;
                    let elapsed = now.duration_since(start).as_secs_f64();
                    if elapsed >= 0.5 {
                        state.capture_fps = state.fps_window_count as f64 / elapsed;
                        state.fps_window_start = Some(now);
                        state.fps_window_count = 0;
                    }
                }
            }
            if sequence & (1<<60) != 0 {state.decoded_ltr = None;}
            if sequence & (1<<62) != 0 {
                state.decoded_ltr=Some(((sequence>>16) as u32,sequence as u16));
            }
            let mut dropped = None;
            if state.pending.len() >= MAX_PACED_VIDEO_FRAMES {
                dropped = state.pending.pop_front();
                state.dropped_frames = state.dropped_frames.wrapping_add(1);
            }
            state.pending.push_back(frame);
            dropped
        };
        drop(dropped_frame);
        let _ = self.frame_wakeup_tx.try_send(());
    }
}

pub fn format_fourcc(fourcc: u32) -> String {
    let bytes = fourcc.to_be_bytes();
    if bytes.iter().all(|b| b.is_ascii_graphic() || *b == b' ') {
        String::from_utf8_lossy(&bytes).into_owned()
    } else {
        format!("0x{fourcc:08x}")
    }
}

#[cfg(test)]
mod shared_state_tests {
    use super::*;

    #[test]
    fn pending_cursor_restore_is_taken_exactly_once() {
        let (shared, _wake_rx, _event_rx) = SharedBridgeState::create();
        assert_eq!(shared.take_pending_cursor_restore(), None);
        shared.note_cursor_restore(3);
        assert_eq!(shared.take_pending_cursor_restore(), Some(3));
        assert_eq!(shared.take_pending_cursor_restore(), None);
    }
}
