//! One ScreenCaptureKit stream for the desktop picture and, when asked, the
//! system mix. Audio never starts a capture by itself.

use std::ffi::CStr;
use std::os::raw::{c_char, c_int, c_void};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use deskpane_media_win::{
    pipeline::{AcquireSample, SnapshotResult},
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
    desktop_id: u64,
    announced: AtomicBool,
    lost: AtomicBool,
}

struct AudioHook {
    tx: mpsc::Sender<AudioPipelineEvent>,
    encoder: Mutex<OpusAudioEncoder>,
    stream_id: u16,
    ready: AtomicBool,
    codec: deskpane_protocol::AudioCodec,
    sample_rate: u32,
    channels: u8,
    frame_duration_ms: u16,
    bitrate_bps: u32,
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
            desktop_id: u64::from(display.id),
            announced: AtomicBool::new(false),
            lost: AtomicBool::new(false),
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
        open_audio(config, event_tx, encoder)
    }
}

fn open_audio(
    config: AudioCaptureConfig,
    event_tx: mpsc::Sender<AudioPipelineEvent>,
    encoder: OpusAudioEncoder,
) -> Result<Box<dyn AudioStreamProducerHandle>, String> {
    {
        let mut hook = AUDIO.lock().unwrap();
        if hook.is_some() {
            return Err("system audio is already running".into());
        }
        *hook = Some(AudioHook {
            tx: event_tx,
            encoder: Mutex::new(encoder),
            stream_id: config.stream_id,
            ready: AtomicBool::new(false),
            codec: config.codec,
            sample_rate: config.sample_rate,
            channels: config.channels,
            frame_duration_ms: config.frame_duration_ms,
            bitrate_bps: config.bitrate_bps,
        });
    }
    set_live_audio(true);
    Ok(Box::new(AudioProducer { stream_id: config.stream_id }))
}

fn started_event(hook: &AudioHook) -> AudioPipelineEvent {
    AudioPipelineEvent::Started {
        stream_id: hook.stream_id,
        codec: hook.codec,
        sample_rate: hook.sample_rate,
        channels: hook.channels,
        frame_duration_ms: hook.frame_duration_ms,
        bitrate_bps: hook.bitrate_bps,
        device_name: "System audio".into(),
    }
}

fn note_audio_ready() {
    let pending = {
        let guard = AUDIO.lock().unwrap();
        let Some(hook) = guard.as_ref() else {
            return;
        };
        if hook.ready.swap(true, Ordering::AcqRel) {
            return;
        }
        (hook.tx.clone(), started_event(hook))
    };
    if pending.0.try_send(pending.1).is_err() {
        let mut guard = AUDIO.lock().unwrap();
        if guard.as_ref().is_some_and(|hook| hook.tx.is_closed()) {
            guard.take();
        } else if let Some(hook) = guard.as_mut() {
            hook.ready.store(false, Ordering::Release);
        }
    }
}

fn note_audio_failed() {
    let taken = AUDIO.lock().unwrap().take();
    let Some(hook) = taken else {
        return;
    };
    set_live_audio(false);
    let _ = hook.tx.try_send(AudioPipelineEvent::Error {
        stream_id: hook.stream_id,
        message: "audio-output-failed".into(),
    });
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
        let _ = hook.tx.try_send(AudioPipelineEvent::Stopped { stream_id: self.stream_id });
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

#[cfg(test)]
fn test_clear_audio_ready() {
    if let Some(hook) = AUDIO.lock().unwrap().as_ref() {
        hook.ready.store(false, Ordering::Release);
    }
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
        if !hook.ready.load(Ordering::Acquire) {
            return;
        }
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

fn publish_picture(live: &Live, annex_b: Vec<u8>, idr: bool, reused: bool, width: u32, height: u32, ts: u64) {
    live.lost.store(false, Ordering::Release);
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
    let _ = live.sink.push(StreamPipelineEvent::Capture {
        acquire: AcquireSample {
            fps: live.fps,
            ordinary: Some(true),
            snapshot: SnapshotResult::Copied,
            ..Default::default()
        },
        polled_at: Instant::now(),
        desktop_id: live.desktop_id,
        idle: reused,
        reused,
        wait_us: 0,
        convert_us: 0,
        encode_us: 0,
        target_bps: 12_000_000,
        rate: (false, None),
    });
    let _ = live.sink.push(StreamPipelineEvent::Frame(EncodedVideoFrame {
        recovery: Default::default(),
        codec: VideoCodec::H264,
        is_idr: idr,
        capture_ts_us: ts,
        width,
        height,
        annex_b,
    }));
}

fn publish_picture_lost(live: &Live) {
    if live.lost.swap(true, Ordering::AcqRel) {
        return;
    }
    live.announced.store(false, Ordering::Release);
    let _ = live.sink.push(StreamPipelineEvent::SecureDesktopProtected {
        stream_id: live.stream_id,
        reason: "picture-lost".into(),
    });
}

unsafe extern "C" fn on_video(
    ctx: *mut c_void,
    bytes: *const u8,
    len: usize,
    idr: u8,
    reused: u8,
    width: u32,
    height: u32,
    ts: u64,
) {
    if ctx.is_null() || bytes.is_null() || len == 0 || width == 0 || height == 0 {
        return;
    }
    let live = &*ctx.cast::<Live>();
    let annex_b = std::slice::from_raw_parts(bytes, len).to_vec();
    publish_picture(live, annex_b, idr != 0, reused != 0, width, height, ts);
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
    if code == 5 {
        note_audio_ready();
        return;
    }
    if code == 6 {
        note_audio_failed();
        return;
    }
    if code == 4 {
        publish_picture_lost(live);
        return;
    }
    if code == 3 {
        publish_picture_lost(live);
    }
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
    use crate::desktop::DesktopBackend;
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

    fn idr_frame(ts: u64) -> EncodedVideoFrame {
        EncodedVideoFrame {
            recovery: Default::default(),
            codec: VideoCodec::H264,
            is_idr: true,
            capture_ts_us: ts,
            width: 1280,
            height: 800,
            annex_b: vec![0, 0, 0, 1, 0x65],
        }
    }

    #[test]
    fn annex_b_keeps_one_parameter_set_pair_and_idle_keeps_the_picture() {
        assert_eq!(unsafe { ffi::dp_test_idr_keeps_parameter_sets() }, 0);
        assert_eq!(unsafe { ffi::dp_test_idle_keeps_the_picture() }, 1);
        assert_eq!(unsafe { ffi::dp_test_audio_plan() }, 0);
    }

    #[test]
    fn a_presented_picture_binds_independent_input_and_a_loss_clears_it() {
        let probe = crate::video_stream::ControlProbe::new();
        let live = Live {
            sink: probe.sink(),
            stream_id: 1,
            fps: 60,
            desktop_id: 42,
            announced: AtomicBool::new(false),
            lost: AtomicBool::new(false),
        };
        assert!(probe.input_epoch().is_none());
        assert!(!probe.accepts(None));
        assert!(!probe.accepts(Some(1)));

        let desktop = crate::macos::MacosDesktop::with_probe(permissions::Grants {
            screen_recording: true,
            accessibility: true,
            audio_exclusion: true,
        });
        desktop.inject_key(deskpane_protocol::KeyCode::KeyA, true, false).unwrap();
        desktop
            .inject_mouse_move(deskpane_protocol::VirtualPoint {
                desktop_x: 8,
                desktop_y: 9,
                win32_abs_x: 0,
                win32_abs_y: 0,
            })
            .unwrap();
        desktop
            .inject_mouse_button(deskpane_protocol::MouseButton::Left, true)
            .unwrap();

        publish_picture(&live, vec![0, 0, 0, 1, 0x65], true, false, 1280, 800, 10);
        let epoch = probe.input_epoch().expect("capture binds a token");
        assert!(!probe.accepts(Some(epoch)));
        let media = probe.media_epoch();
        let seq = probe.seq();
        probe.confirm_latest();
        assert!(probe.accepts(Some(epoch)));
        assert!(!probe.accepts(Some(media)));

        publish_picture(&live, vec![0, 0, 0, 1, 0x65], true, false, 1280, 800, 20);
        publish_picture(&live, vec![0, 0, 0, 1, 0x65], true, true, 1280, 800, 30);
        assert_eq!(probe.input_epoch(), Some(epoch));
        assert!(probe.accepts(Some(epoch)));

        publish_picture_lost(&live);
        assert!(probe.input_epoch().is_none());
        assert!(!probe.accepts(Some(epoch)));
        assert!(live.sink.push(StreamPipelineEvent::Frame(idr_frame(40))));
        probe.confirm_latest();
        probe.ack(media, seq);
        assert!(probe.input_epoch().is_none());
        assert!(!probe.accepts(Some(epoch)));

        publish_picture(&live, vec![0, 0, 0, 1, 0x65], true, false, 1280, 800, 50);
        let resumed = probe.input_epoch().expect("a new picture binds a new token");
        assert_ne!(resumed, epoch);
        assert!(!probe.accepts(Some(resumed)));
        probe.ack(media, seq);
        assert!(!probe.accepts(Some(resumed)));
        probe.confirm_latest();
        assert!(probe.accepts(Some(resumed)));
        assert!(!probe.accepts(Some(epoch)));

        assert!(live.sink.push(StreamPipelineEvent::Stopped { stream_id: 1 }));
        assert!(probe.input_epoch().is_none());
        assert!(!probe.accepts(Some(resumed)));
        assert!(live.sink.push(StreamPipelineEvent::Frame(idr_frame(60))));
        probe.confirm_latest();
        assert!(probe.input_epoch().is_none());
        assert!(!probe.accepts(Some(resumed)));
    }

    #[tokio::test]
    async fn audio_hooks_start_stop_and_survive_a_full_or_closed_queue() {
        struct ClearAudio;
        impl Drop for ClearAudio {
            fn drop(&mut self) {
                AUDIO.lock().unwrap().take();
            }
        }
        let _clear = ClearAudio;
        AUDIO.lock().unwrap().take();

        let encoder = |id: u16| {
            OpusAudioEncoder::new(OpusEncoderConfig {
                stream_id: id,
                ..Default::default()
            })
            .unwrap()
        };
        let config = |id: u16| AudioCaptureConfig {
            stream_id: id,
            ..Default::default()
        };
        let pcm = vec![0.2_f32; 480];

        let (tx, mut rx) = mpsc::channel(4);
        let running = open_audio(config(1), tx, encoder(1)).unwrap();
        let (extra_tx, _extra_rx) = mpsc::channel(1);
        assert!(open_audio(config(2), extra_tx, encoder(2)).is_err());
        assert!(audio_installed());
        deliver_audio(2, 1, &pcm);
        assert!(rx.try_recv().is_err());
        note_audio_ready();
        assert!(matches!(rx.try_recv().unwrap(), AudioPipelineEvent::Started { stream_id: 1, .. }));
        deliver_audio(2, 2, &pcm);
        assert!(matches!(rx.try_recv().unwrap(), AudioPipelineEvent::Frame(_)));
        deliver_audio(1, 3, &vec![0.2; 240]);
        assert!(matches!(rx.try_recv().unwrap(), AudioPipelineEvent::Frame(_)));
        running.stop();
        assert!(matches!(rx.try_recv().unwrap(), AudioPipelineEvent::Stopped { stream_id: 1 }));
        assert!(!audio_installed());
        deliver_audio(2, 4, &pcm);
        assert!(rx.try_recv().is_err());

        let (tx, mut rx) = mpsc::channel(4);
        let again = open_audio(config(3), tx, encoder(3)).unwrap();
        note_audio_ready();
        assert!(matches!(rx.try_recv().unwrap(), AudioPipelineEvent::Started { stream_id: 3, .. }));
        deliver_audio(2, 5, &pcm);
        assert!(matches!(rx.try_recv().unwrap(), AudioPipelineEvent::Frame(_)));
        again.stop();
        assert!(matches!(rx.try_recv().unwrap(), AudioPipelineEvent::Stopped { stream_id: 3 }));
        assert!(!audio_installed());

        let (tx, mut rx) = mpsc::channel(1);
        let full = open_audio(config(4), tx, encoder(4)).unwrap();
        note_audio_ready();
        test_clear_audio_ready();
        note_audio_ready();
        assert!(audio_installed());
        assert!(matches!(rx.try_recv().unwrap(), AudioPipelineEvent::Started { stream_id: 4, .. }));
        assert!(rx.try_recv().is_err());
        deliver_audio(2, 6, &pcm);
        assert!(rx.try_recv().is_err());
        note_audio_ready();
        assert!(matches!(rx.try_recv().unwrap(), AudioPipelineEvent::Started { stream_id: 4, .. }));
        deliver_audio(2, 7, &pcm);
        assert!(matches!(rx.try_recv().unwrap(), AudioPipelineEvent::Frame(_)));
        deliver_audio(2, 8, &pcm);
        full.stop();
        assert!(!audio_installed());

        let (tx, rx_closed) = mpsc::channel(1);
        let closed = open_audio(config(6), tx, encoder(6)).unwrap();
        drop(rx_closed);
        note_audio_ready();
        assert!(!audio_installed());
        drop(closed);

        let (tx, mut rx) = mpsc::channel(2);
        let failed = open_audio(config(7), tx, encoder(7)).unwrap();
        note_audio_failed();
        assert!(!audio_installed());
        assert!(matches!(rx.try_recv().unwrap(), AudioPipelineEvent::Error { message, .. } if message == "audio-output-failed"));
        drop(failed);
        let (tx, mut rx) = mpsc::channel(2);
        let recovered = open_audio(config(8), tx, encoder(8)).unwrap();
        note_audio_ready();
        assert!(matches!(rx.try_recv().unwrap(), AudioPipelineEvent::Started { stream_id: 8, .. }));
        deliver_audio(2, 9, &pcm);
        assert!(matches!(rx.try_recv().unwrap(), AudioPipelineEvent::Frame(_)));
        recovered.stop();
        assert!(!audio_installed());
    }
}
