//! One ScreenCaptureKit stream for the desktop picture and, when asked, the
//! system mix. Audio never starts a capture by itself.

use std::ffi::CStr;
use std::os::raw::{c_char, c_int, c_void};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use deskpane_media_win::{
    AudioCaptureConfig, AudioPipelineEvent, EncodedVideoFrame, EncoderTier, OpusAudioEncoder,
    OpusEncoderConfig, StreamPipelineConfig, StreamPipelineEvent,
};
use deskpane_protocol::{
    AudioCaptureMode, CaptureTarget, StreamCursorMode, VideoChroma, VideoCodec,
};
use tokio::sync::mpsc;

use crate::audio_stream::{AudioStreamProducerHandle, AudioStreamProvider};
use crate::video_stream::{VideoStreamProducerHandle, VideoStreamProvider};

use super::ffi::{self, DpCaptureRequest};
use super::geometry;
use super::permissions;

struct Live {
    sink: crate::video_stream::VideoSink,
    stream_id: u16,
    fps: u32,
    announced: AtomicBool,
}

struct AudioHook {
    tx: mpsc::Sender<AudioPipelineEvent>,
    encoder: Mutex<OpusAudioEncoder>,
    stream_id: u16,
}

/// Capture handle currently owned by a video producer.
/// The capture queue must never lock this.
static LIVE: Mutex<Option<usize>> = Mutex::new(None);
static AUDIO: Mutex<Option<AudioHook>> = Mutex::new(None);

pub fn video_provider() -> Arc<dyn VideoStreamProvider> {
    Arc::new(MacosVideoProvider)
}

pub fn audio_provider() -> Arc<dyn AudioStreamProvider> {
    Arc::new(MacosAudioProvider)
}

/// Rejects a capture before ScreenCaptureKit is opened.
pub fn capture_gate(config: &StreamPipelineConfig, screen_recording: bool) -> Result<(), String> {
    if matches!(config.target, CaptureTarget::Window { .. }) {
        return Err("this Mac shares a whole display only".into());
    }
    if !config.codec_prefs.is_empty() && !config.codec_prefs.contains(&VideoCodec::H264) {
        return Err("this Mac encodes H.264 only".into());
    }
    if !screen_recording {
        return Err(permissions::SCREEN_RECORDING.into());
    }
    Ok(())
}

struct MacosVideoProvider;

impl VideoStreamProvider for MacosVideoProvider {
    fn start_stream(
        &self,
        config: StreamPipelineConfig,
        sink: crate::video_stream::VideoSink,
    ) -> Result<Box<dyn VideoStreamProducerHandle>, String> {
        capture_gate(&config, permissions::live().screen_recording)?;
        let display_id = match &config.target {
            CaptureTarget::Display { display_id } => display_id.as_str(),
            CaptureTarget::Window { .. } => return Err("this Mac shares a whole display only".into()),
        };
        let display = geometry::find_display(display_id)?;
        let (width, height) = geometry::encode_size(display.width_px, display.height_px, geometry::MAX_LONG_EDGE);
        let fps = geometry::capture_fps(config.max_fps);
        let bt709 = matches!(
            config.color_matrix,
            deskpane_media_win::ColorMatrix::Bt709FullRange
        );
        let shows_cursor = matches!(config.cursor_mode, StreamCursorMode::RemoteOnly);
        let capture_audio = u8::from(audio_installed() && permissions::live().audio_exclusion);
        let live = Box::new(Live {
            sink,
            stream_id: config.stream_id,
            fps,
            announced: AtomicBool::new(false),
        });
        let ctx = Box::into_raw(live);
        let request = DpCaptureRequest {
            display_id: display.id,
            width,
            height,
            fps,
            shows_cursor: u8::from(shows_cursor),
            capture_audio,
            bt709: u8::from(bt709),
        };
        let handle = unsafe {
            ffi::dp_capture_start(
                &request,
                ctx.cast(),
                on_video,
                on_audio,
                on_event,
            )
        };
        if handle.is_null() {
            drop(unsafe { Box::from_raw(ctx) });
            return Err("capture-start-failed".into());
        }
        let handle = handle as usize;
        {
            let mut slot = LIVE.lock().unwrap();
            *slot = Some(handle);
        }
        if audio_installed() {
            set_live_audio(true);
        }
        Ok(Box::new(VideoProducer {
            handle: Mutex::new(Some(handle)),
            ctx: Mutex::new(Some(ctx as usize)),
        }))
    }
}

/// `stop` joins the capture queue before freeing `ctx`. Callbacks never lock `LIVE`.
struct VideoProducer {
    handle: Mutex<Option<usize>>,
    ctx: Mutex<Option<usize>>,
}

unsafe impl Send for VideoProducer {}
unsafe impl Sync for VideoProducer {}

impl VideoStreamProducerHandle for VideoProducer {
    fn request_idr(&self) {
        let guard = self.handle.lock().unwrap();
        if let Some(handle) = *guard {
            unsafe { ffi::dp_capture_request_idr(handle as *mut c_void) };
        }
    }

    fn set_fps(&self, fps: Option<u16>) {
        let Some(fps) = fps else { return };
        let fps = geometry::capture_fps(u32::from(fps));
        let guard = self.handle.lock().unwrap();
        if let Some(handle) = *guard {
            unsafe { ffi::dp_capture_set_fps(handle as *mut c_void, fps) };
        }
    }

    fn stop(&self) {
        let handle = {
            let mut owned = self.handle.lock().unwrap();
            owned.take()
        };
        let Some(handle) = handle else { return };
        {
            let mut slot = LIVE.lock().unwrap();
            if slot.is_some_and(|current| current == handle) {
                *slot = None;
            }
            unsafe { ffi::dp_capture_stop(handle as *mut c_void) };
        }
        if let Some(ctx) = self.ctx.lock().unwrap().take() {
            drop(unsafe { Box::from_raw(ctx as *mut Live) });
        }
    }
}

impl Drop for VideoProducer {
    fn drop(&mut self) {
        self.stop();
    }
}

struct MacosAudioProvider;

impl AudioStreamProvider for MacosAudioProvider {
    fn start_stream(
        &self,
        config: AudioCaptureConfig,
        event_tx: mpsc::Sender<AudioPipelineEvent>,
    ) -> Result<Box<dyn AudioStreamProducerHandle>, String> {
        if !matches!(config.capture_mode, AudioCaptureMode::SystemAll) {
            return Err("this Mac shares the system mix only".into());
        }
        let grants = permissions::live();
        if !grants.audio_exclusion {
            return Err("system audio is not available".into());
        }
        if !grants.screen_recording {
            return Err(permissions::SCREEN_RECORDING.into());
        }
        let encoder = OpusAudioEncoder::for_codec(
            OpusEncoderConfig {
                stream_id: config.stream_id,
                sample_rate: config.sample_rate,
                channels: config.channels,
                frame_duration_ms: config.frame_duration_ms,
                bitrate_bps: config.bitrate_bps,
            },
            config.codec,
        )
        .map_err(|error| error.to_string())?;
        {
            let mut hook = AUDIO.lock().unwrap();
            if hook.is_some() {
                return Err("system audio is already running".into());
            }
            *hook = Some(AudioHook {
                tx: event_tx.clone(),
                encoder: Mutex::new(encoder),
                stream_id: config.stream_id,
            });
        }
        let started = AudioPipelineEvent::Started {
            stream_id: config.stream_id,
            codec: config.codec,
            sample_rate: config.sample_rate,
            channels: config.channels,
            frame_duration_ms: config.frame_duration_ms,
            bitrate_bps: config.bitrate_bps,
            device_name: "System audio".into(),
        };
        if event_tx.blocking_send(started).is_err() {
            let _ = AUDIO.lock().unwrap().take();
            return Err("system audio is already running".into());
        }
        set_live_audio(true);
        Ok(Box::new(AudioProducer { stream_id: config.stream_id }))
    }
}

struct AudioProducer {
    stream_id: u16,
}

impl AudioStreamProducerHandle for AudioProducer {
    fn stop(&self) {
        let taken = {
            let mut hook = AUDIO.lock().unwrap();
            if hook.as_ref().is_some_and(|item| item.stream_id == self.stream_id) {
                hook.take()
            } else {
                None
            }
        };
        let Some(hook) = taken else { return };
        set_live_audio(false);
        let _ = hook.tx.blocking_send(AudioPipelineEvent::Stopped { stream_id: self.stream_id });
    }
}

impl Drop for AudioProducer {
    fn drop(&mut self) {
        self.stop();
    }
}

fn audio_installed() -> bool {
    AUDIO.lock().unwrap().is_some()
}

fn set_live_audio(enabled: bool) {
    let slot = LIVE.lock().unwrap();
    if let Some(handle) = *slot {
        unsafe { ffi::dp_capture_set_audio(handle as *mut c_void, u8::from(enabled)) };
    }
}

fn deliver_audio(channels: u32, ts: u64, pcm: &[f32]) {
    let stereo = (channels == 1).then(|| {
        pcm.iter().flat_map(|sample| [*sample, *sample]).collect::<Vec<_>>()
    });
    let input: &[f32] = stereo.as_deref().unwrap_or(pcm);
    let pending = {
        let guard = AUDIO.lock().unwrap();
        let Some(hook) = guard.as_ref() else {
            return;
        };
        let tx = hook.tx.clone();
        let mut encoded = Vec::new();
        if hook
            .encoder
            .lock()
            .unwrap()
            .push_interleaved_pcm(input, ts, &mut encoded)
            .is_err()
        {
            return;
        }
        (tx, encoded)
    };
    for frame in pending.1 {
        if pending.0.try_send(AudioPipelineEvent::Frame(frame)).is_err() {
            break;
        }
    }
}

unsafe extern "C" fn on_video(
    ctx: *mut c_void,
    bytes: *const u8,
    len: usize,
    idr: u8,
    width: u32,
    height: u32,
    ts: u64,
) {
    if ctx.is_null() || bytes.is_null() || len == 0 || width == 0 || height == 0 {
        return;
    }
    let live = &*ctx.cast::<Live>();
    let annex_b = std::slice::from_raw_parts(bytes, len).to_vec();
    if live
        .announced
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_ok()
    {
        let _ = live.sink.push(StreamPipelineEvent::Started {
            stream_id: live.stream_id,
            codec: VideoCodec::H264,
            tier: EncoderTier::VideoToolbox,
            width,
            height,
            fps: live.fps,
        });
        let _ = live.sink.push(StreamPipelineEvent::Chroma {
            stream_id: live.stream_id,
            chroma: VideoChroma::Yuv420,
            reason: None,
        });
    }
    let _ = live.sink.push(StreamPipelineEvent::Frame(EncodedVideoFrame {
        recovery: Default::default(),
        codec: VideoCodec::H264,
        is_idr: idr != 0,
        capture_ts_us: ts,
        width,
        height,
        annex_b,
    }));
}

unsafe extern "C" fn on_audio(
    _ctx: *mut c_void,
    samples: *const f32,
    frames: u32,
    channels: u32,
    rate: u32,
    ts: u64,
) {
    if samples.is_null() || frames == 0 || rate != 48_000 || (channels != 1 && channels != 2) {
        return;
    }
    let count = frames as usize * channels as usize;
    let pcm = std::slice::from_raw_parts(samples, count);
    deliver_audio(channels, ts, pcm);
}

unsafe extern "C" fn on_event(ctx: *mut c_void, code: c_int, text: *const c_char) {
    if ctx.is_null() {
        return;
    }
    let live = &*ctx.cast::<Live>();
    let message = if code == 3 {
        permissions::SCREEN_RECORDING.to_string()
    } else if text.is_null() {
        "capture-stopped".into()
    } else {
        CStr::from_ptr(text).to_string_lossy().into_owned()
    };
    let _ = live.sink.push(StreamPipelineEvent::Error {
        stream_id: live.stream_id,
        message,
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use deskpane_media_win::ColorMatrix;

    fn display_config(codecs: Vec<VideoCodec>) -> StreamPipelineConfig {
        StreamPipelineConfig {
            window_capture: None,
            recovery: None,
            stream_id: 1,
            target: CaptureTarget::Display { display_id: String::new() },
            codec_prefs: codecs,
            max_fps: 60,
            cursor_mode: StreamCursorMode::RemoteOnly,
            color_matrix: ColorMatrix::Bt709FullRange,
            chroma_444: false,
            adaptive_encoding: false,
            adaptive_encoding_steps: false,
        }
    }

    fn nal_types(annex: &[u8]) -> Vec<u8> {
        let mut types = Vec::new();
        let mut index = 0;
        while index + 3 < annex.len() {
            if annex[index..].starts_with(&[0, 0, 0, 1]) && index + 4 < annex.len() {
                types.push(annex[index + 4] & 0x1f);
                index += 5;
            } else if annex[index..].starts_with(&[0, 0, 1]) {
                types.push(annex[index + 3] & 0x1f);
                index += 4;
            } else {
                index += 1;
            }
        }
        types
    }

    #[test]
    fn a_window_target_is_refused_before_capture() {
        let mut config = display_config(Vec::new());
        config.target = CaptureTarget::Window { hwnd: 1, pid: 2, include_popups: true };
        let error = capture_gate(&config, true).unwrap_err();
        assert!(error.contains("display"));
    }

    #[test]
    fn only_h264_is_accepted() {
        assert!(capture_gate(&display_config(vec![VideoCodec::Hevc]), true).is_err());
        assert!(capture_gate(&display_config(vec![VideoCodec::H264, VideoCodec::Hevc]), true).is_ok());
        assert!(capture_gate(&display_config(Vec::new()), true).is_ok());
    }

    #[test]
    fn missing_screen_recording_stops_at_the_gate() {
        let error = capture_gate(&display_config(Vec::new()), false).unwrap_err();
        assert_eq!(error, permissions::SCREEN_RECORDING);
        let granted = permissions::live().screen_recording;
        assert_eq!(capture_gate(&display_config(Vec::new()), granted).is_ok(), granted);
    }

    #[test]
    fn synthetic_gray_roundtrips_through_videotoolbox() {
        let mut ptr = std::ptr::null_mut();
        let mut len = 0usize;
        let mut width = 0u32;
        let mut height = 0u32;
        let encoded = unsafe {
            ffi::dp_encode_synthetic(64, 64, 140, &mut ptr, &mut len, &mut width, &mut height)
        };
        assert_eq!(encoded, 0);
        let bytes = unsafe { std::slice::from_raw_parts(ptr, len) }.to_vec();
        let types = nal_types(&bytes);
        assert!(types.contains(&7) && types.contains(&8) && types.contains(&5), "{types:?}");
        let mut decoded_w = 0u32;
        let mut decoded_h = 0u32;
        let mut y = 0u8;
        let decoded = unsafe {
            ffi::dp_decode_y_average(bytes.as_ptr(), bytes.len(), &mut decoded_w, &mut decoded_h, &mut y)
        };
        unsafe { ffi::dp_free(ptr.cast()) };
        assert_eq!(decoded, 0);
        assert_eq!((decoded_w, decoded_h), (width, height));
        assert!((100..=180).contains(&y), "decoded Y {y}");
    }

    #[test]
    fn a_simulated_desktop_does_not_keep_the_real_providers() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::config::HostStore::new(dir.path()).unwrap();
        let state = store.load_state().unwrap();
        let desktop = Arc::new(crate::desktop::mock::MockDesktopBackend::default());
        let runtime = crate::session::HostRuntime::new(store, state, desktop, None);
        assert!(runtime.video_stream_provider.is_none());
        assert!(runtime.audio_stream_provider.is_none());
    }
}
