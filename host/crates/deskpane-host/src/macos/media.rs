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
    session: Shared,
    sink: crate::video_stream::VideoSink,
    stream_id: u16,
    fps: std::sync::atomic::AtomicU32,
    desktop_id: u64,
    announced: AtomicBool,
    lost: AtomicBool,
}

struct AudioHook {
    tx: mpsc::Sender<AudioPipelineEvent>,
    encoder: OpusAudioEncoder,
    stream_id: u16,
    generation: u64,
    ready: bool,
    codec: deskpane_protocol::AudioCodec,
    sample_rate: u32,
    channels: u8,
    frame_duration_ms: u16,
    bitrate_bps: u32,
}

// One routing table per authenticated desktop session. A late callback
// from a retired capture cannot reach a replacement or a different peer.
type Shared = Arc<Mutex<Session>>;

#[derive(Default)]
struct Session {
    capture: Option<(usize, usize)>, // native handle, callback context
    audio: Option<AudioHook>,
    audio_generation: u64,
}

pub(super) fn providers() -> (Arc<dyn VideoStreamProvider>, Arc<dyn AudioStreamProvider>) {
    let session = Shared::default();
    (Arc::new(MacosVideoProvider(session.clone())), Arc::new(MacosAudioProvider(session)))
}

pub fn video_provider() -> Arc<dyn VideoStreamProvider> {
    providers().0
}

pub fn audio_provider() -> Arc<dyn AudioStreamProvider> {
    providers().1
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

struct MacosVideoProvider(Shared);

impl VideoStreamProvider for MacosVideoProvider {
    // VideoToolbox H.264 only: no HEVC reference recovery, and capture
    // never exceeds 60 frames per second.
    fn supports_hevc_recovery(&self) -> bool {
        false
    }

    fn max_fps(&self) -> u32 {
        60
    }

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
        let mut session = self.0.lock().unwrap();
        let capture_audio = u8::from(session.audio.is_some() && permissions::live().audio_exclusion);
        let audio_generation = if session.audio.is_some() {
            session.audio_generation += 1;
            let generation = session.audio_generation;
            if let Some(hook) = session.audio.as_mut() {
                hook.generation = generation;
                hook.ready = false;
            }
            generation
        } else {
            0
        };
        let live = Box::new(Live {
            session: self.0.clone(),
            sink,
            stream_id: config.stream_id,
            fps: std::sync::atomic::AtomicU32::new(fps),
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
            audio_generation,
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
        session.capture = Some((handle, ctx as usize));
        Ok(Box::new(VideoProducer {
            session: self.0.clone(),
            handle: Mutex::new(Some(handle)),
            ctx: Mutex::new(Some(ctx as usize)),
        }))
    }
}

/// `stop` joins the capture queue before freeing `ctx`. Callbacks never lock `LIVE`.
struct VideoProducer {
    session: Shared,
    handle: Mutex<Option<usize>>,
    ctx: Mutex<Option<usize>>,
}


impl VideoStreamProducerHandle for VideoProducer {
    fn request_idr(&self) {
        let guard = self.handle.lock().unwrap();
        if let Some(handle) = *guard {
            unsafe { ffi::dp_capture_request_idr(handle as *mut c_void) };
        }
    }

    fn set_fps(&self, fps: Option<u16>) {
        // Clearing the cap restores the 60 fps default instead of leaving
        // whatever rate was last set in place. The reported rate changes
        // only when the native update is confirmed (on_event code 7), so
        // a failed update never publishes a rate capture cannot reach.
        let fps = geometry::capture_fps(fps.map(u32::from).unwrap_or(60));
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
        // Release the session lock before joining the native queue. Audio
        // depends on this capture, so settle it here instead of leaving it
        // Running and silent until a new video stream arrives.
        {
            let mut session = self.session.lock().unwrap();
            if session.capture.is_some_and(|(current, _)| current == handle) {
                session.capture = None;
                session.fail_audio("capture-stopped");
            }
        }
        unsafe { ffi::dp_capture_stop(handle as *mut c_void) };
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

struct MacosAudioProvider(Shared);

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
        open_audio(&self.0, config, event_tx, encoder)
    }
}

fn open_audio(
    session: &Shared,
    config: AudioCaptureConfig,
    event_tx: mpsc::Sender<AudioPipelineEvent>,
    encoder: OpusAudioEncoder,
) -> Result<Box<dyn AudioStreamProducerHandle>, String> {
    let producer = AudioProducer { session: session.clone(), tx: event_tx.downgrade() };
    {
        let mut state = session.lock().unwrap();
        if state.audio.is_some() {
            return Err("system audio is already running".into());
        }
        // Audio never starts a capture by itself. Refuse without a live
        // capture so the request settles at once instead of hanging in
        // Starting until a video stream happens to appear.
        if state.capture.is_none() {
            return Err("capture-unavailable".into());
        }
        state.audio_generation += 1;
        let generation = state.audio_generation;
        state.audio = Some(AudioHook {
            tx: event_tx,
            encoder,
            stream_id: config.stream_id,
            generation,
            ready: false,
            codec: config.codec,
            sample_rate: config.sample_rate,
            channels: config.channels,
            frame_duration_ms: config.frame_duration_ms,
            bitrate_bps: config.bitrate_bps,
        });
        state.set_live_audio(true, generation);
    }
    Ok(Box::new(producer))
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
        generation: hook.generation,
    }
}

impl Session {
    fn note_audio_ready(&mut self, generation: u64) {
        let Some(hook) = self.audio.as_mut() else { return };
        if hook.generation != generation || hook.ready {
            return;
        }
        hook.ready = hook.tx.try_send(started_event(hook)).is_ok();
        if hook.tx.is_closed() {
            self.audio = None;
            self.set_live_audio(false, generation);
        }
    }

    #[cfg(test)]
    fn note_audio_failed(&mut self, generation: u64) {
        self.note_audio_failed_with(generation, "audio-output-failed");
    }

    fn note_audio_failed_with(&mut self, generation: u64, message: &str) {
        let Some(hook) = self.audio.as_ref() else { return };
        if hook.generation != generation {
            return;
        }
        self.fail_audio(message);
    }

    fn fail_audio(&mut self, message: &str) {
        let Some(hook) = self.audio.take() else { return };
        self.set_live_audio(false, hook.generation);
        let event = AudioPipelineEvent::Error {
            stream_id: hook.stream_id,
            message: message.into(),
            generation: hook.generation,
        };
        // A terminal error must not be dropped under backpressure: if the
        // queue is full, deliver it from a thread once room appears.
        // The hook is already removed, so a delayed delivery cannot
        // affect a replacement registration.
        match hook.tx.try_send(event) {
            Ok(()) | Err(mpsc::error::TrySendError::Closed(_)) => {}
            Err(mpsc::error::TrySendError::Full(event)) => {
                let tx = hook.tx.clone();
                std::thread::spawn(move || {
                    let _ = tx.blocking_send(event);
                });
            }
        }
    }

    // Native configuration is enqueued, never joined, under this lock.
    fn set_live_audio(&self, enabled: bool, generation: u64) {
        if let Some((handle, _)) = self.capture {
            unsafe { ffi::dp_capture_set_audio(handle as *mut c_void, u8::from(enabled), generation) };
        }
    }
}

struct AudioProducer {
    session: Shared,
    tx: mpsc::WeakSender<AudioPipelineEvent>,
}

impl AudioStreamProducerHandle for AudioProducer {
    fn stop(&self) {
        let mut state = self.session.lock().unwrap();
        let Some(tx) = self.tx.upgrade() else { return };
        if !state.audio.as_ref().is_some_and(|hook| hook.tx.same_channel(&tx)) {
            return;
        }
        let hook = state.audio.take().unwrap();
        state.set_live_audio(false, hook.generation);
        let _ = hook.tx.try_send(AudioPipelineEvent::Stopped { stream_id: hook.stream_id });
    }
}

impl Drop for AudioProducer {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Re-express captured PCM in the encoder's channel layout. Stereo into a
/// mono encoder downmixes by averaging, never by feeding both channels as
/// two mono frames; mono into a stereo encoder duplicates.
fn remap_channels(pcm: &[f32], from: u32, to: u32) -> Vec<f32> {
    if from == to {
        return pcm.to_vec();
    }
    let mut out = Vec::with_capacity(pcm.len() / from as usize * to as usize);
    for frame in 0..pcm.len() / from as usize {
        let base = frame * from as usize;
        if from == 2 && to == 1 {
            out.push((pcm[base] + pcm[base + 1]) / 2.0);
        } else {
            out.extend(std::iter::repeat_n(pcm[base], to as usize));
        }
    }
    out
}

fn deliver_audio(session: &mut Session, channels: u32, ts: u64, pcm: &[f32]) {
    let Some(hook) = session.audio.as_mut().filter(|hook| hook.ready) else { return };
    let input: Vec<f32> = remap_channels(pcm, channels, u32::from(hook.channels));
    let input: &[f32] = &input;
    let mut encoded = Vec::new();
    if hook.encoder.push_interleaved_pcm(input, ts, &mut encoded).is_err() {
        return;
    }
    for frame in encoded {
        if hook.tx.try_send(AudioPipelineEvent::Frame(frame)).is_err() {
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
            fps: live.fps.load(Ordering::Acquire),
            cursor_mode: StreamCursorMode::RemoteOnly,
        });
        let _ = live.sink.push(StreamPipelineEvent::Chroma {
            stream_id: live.stream_id,
            chroma: VideoChroma::Yuv420,
            reason: None,
        });
    }
    let _ = live.sink.push(StreamPipelineEvent::Capture {
        acquire: AcquireSample {
            fps: live.fps.load(Ordering::Acquire),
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
    ctx: *mut c_void,
    samples: *const f32,
    frames: u32,
    channels: u32,
    rate: u32,
    ts: u64,
) {
    if samples.is_null() || frames == 0 || rate != 48_000 || (channels != 1 && channels != 2) {
        return;
    }
    let Some(live) = ctx.cast::<Live>().as_ref() else { return };
    let mut session = live.session.lock().unwrap();
    if !session.capture.is_some_and(|(_, current)| current == ctx as usize) {
        return;
    }
    let count = frames as usize * channels as usize;
    let pcm = std::slice::from_raw_parts(samples, count);
    deliver_audio(&mut session, channels, ts, pcm);
}

unsafe extern "C" fn on_event(ctx: *mut c_void, code: c_int, text: *const c_char, generation: u64) {
    if ctx.is_null() {
        return;
    }
    let live = &*ctx.cast::<Live>();
    {
        let mut session = live.session.lock().unwrap();
        if !session.capture.is_some_and(|(_, current)| current == ctx as usize) {
            return;
        }
        match code {
            5 => return session.note_audio_ready(generation),
            6 => {
                let message = if text.is_null() {
                    "audio-output-failed".into()
                } else {
                    CStr::from_ptr(text).to_string_lossy()
                };
                return session.note_audio_failed_with(generation, &message);
            }
            7 => {
                if !text.is_null() {
                    let text = unsafe { std::ffi::CStr::from_ptr(text) }
                        .to_str().ok()
                        .and_then(|text| text.parse::<u32>().ok());
                    if let Some(fps) = text.filter(|fps| *fps > 0) {
                        live.fps.store(fps, Ordering::Release);
                    }
                }
                return;
            }
            2 | 3 => {
                session.capture = None;
                session.fail_audio("audio-output-failed");
            }
            _ => {}
        }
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
    fn macos_backend_advertises_only_h264_and_sixty_fps() {
        let video = video_provider();
        assert!(!video.supports_hevc_recovery());
        assert_eq!(video.max_fps(), 60);
    }

    #[test]
    fn encoder_tracks_rate_changes_and_retires_a_rejected_picture() {
        assert_eq!(unsafe { ffi::dp_test_timestamp_monotonic() }, 0);
    }

    #[tokio::test]
    async fn registration_failure_and_audio_only_revocation_close_the_matching_hook() {
        let session = Shared::default();
        let probe = crate::video_stream::ControlProbe::new();
        let mut live = Live {
            session: session.clone(), sink: probe.sink(), stream_id: 1, fps: std::sync::atomic::AtomicU32::new(60), desktop_id: 42,
            announced: AtomicBool::new(false), lost: AtomicBool::new(false),
        };
        let ctx = std::ptr::from_mut(&mut live).cast();
        session.lock().unwrap().capture = Some((0, ctx as usize));
        let start = || {
            let (tx, rx) = mpsc::channel(8);
            let encoder = OpusAudioEncoder::new(OpusEncoderConfig::default()).unwrap();
            let producer = open_audio(&session, AudioCaptureConfig::default(), tx, encoder).unwrap();
            let generation = session.lock().unwrap().audio.as_ref().unwrap().generation;
            (producer, rx, generation)
        };
        let pcm = [0.2_f32; 480];
        let sample = || unsafe { on_audio(ctx, pcm.as_ptr(), 240, 2, 48_000, 1) };
        for registration_failure in [1, 0] {
            session.lock().unwrap().capture = Some((0, ctx as usize));
            let (producer, mut rx, generation) = start();
            if registration_failure == 0 {
                unsafe { on_event(ctx, 5, std::ptr::null(), generation) };
                assert!(matches!(rx.try_recv(), Ok(AudioPipelineEvent::Started { .. })));
                sample();
                assert!(matches!(rx.try_recv(), Ok(AudioPipelineEvent::Frame(_))));
            }
            assert_eq!(unsafe { ffi::dp_test_audio_gating(ctx, on_event, registration_failure, generation) }, 0);
            assert!(matches!(rx.try_recv(), Ok(AudioPipelineEvent::Error { .. })));
            sample();
            assert!(rx.try_recv().is_err());
            // The new producer reuses the stream number. Neither dropping
            // its predecessor nor a stale callback may affect this turn.
            session.lock().unwrap().capture = Some((0, 0));
            let (replacement, mut next, replacement_generation) = start();
            drop(producer);
            // A delayed result for the previous registration is ignored.
            session.lock().unwrap().note_audio_ready(generation);
            session.lock().unwrap().note_audio_failed(generation);
            assert!(next.try_recv().is_err());
            assert!(session.lock().unwrap().audio.is_some());
            session.lock().unwrap().note_audio_ready(replacement_generation);
            assert!(matches!(next.try_recv(), Ok(AudioPipelineEvent::Started { .. })));
            sample();
            assert!(next.try_recv().is_err());
            drop(replacement);
        }
    }

    #[tokio::test]
    async fn audio_without_a_capture_is_refused_and_a_stale_generation_is_inert() {
        let session = Shared::default();
        let (tx, _rx) = mpsc::channel(4);
        let encoder = OpusAudioEncoder::new(OpusEncoderConfig::default()).unwrap();
        assert!(open_audio(&session, AudioCaptureConfig::default(), tx, encoder).is_err());
        assert!(session.lock().unwrap().audio.is_none());
        session.lock().unwrap().capture = Some((0, 0));
        let start = || {
            let (tx, rx) = mpsc::channel(4);
            let encoder = OpusAudioEncoder::new(OpusEncoderConfig::default()).unwrap();
            let producer = open_audio(&session, AudioCaptureConfig::default(), tx, encoder).unwrap();
            let generation = session.lock().unwrap().audio.as_ref().unwrap().generation;
            (producer, rx, generation)
        };
        let (first, _first_rx, first_generation) = start();
        first.stop();
        let (second, mut second_rx, second_generation) = start();
        assert_ne!(first_generation, second_generation);
        session.lock().unwrap().note_audio_ready(first_generation);
        session.lock().unwrap().note_audio_failed(first_generation);
        assert!(second_rx.try_recv().is_err());
        assert!(session.lock().unwrap().audio.is_some());
        session.lock().unwrap().note_audio_ready(second_generation);
        assert!(matches!(second_rx.try_recv(), Ok(AudioPipelineEvent::Started { .. })));
        session.lock().unwrap().note_audio_failed(second_generation);
        assert!(matches!(second_rx.try_recv(), Ok(AudioPipelineEvent::Error { .. })));
        assert!(session.lock().unwrap().audio.is_none());
        drop(second);
    }

    #[tokio::test]
    async fn mono_downmixes_stereo_and_stereo_duplicates_mono_in_one_packet_each() {
        for channels in [1_u8, 2_u8] {
            let session = Shared::default();
            session.lock().unwrap().capture = Some((0, 0));
            let config = AudioCaptureConfig { channels, ..Default::default() };
            let (tx, mut rx) = mpsc::channel(4);
            let encoder = OpusAudioEncoder::new(OpusEncoderConfig { channels, ..Default::default() }).unwrap();
            let producer = open_audio(&session, config, tx, encoder).unwrap();
            let generation = session.lock().unwrap().audio.as_ref().unwrap().generation;
            session.lock().unwrap().note_audio_ready(generation);
            assert!(matches!(rx.try_recv(), Ok(AudioPipelineEvent::Started { .. })));
            let mut stereo = Vec::new();
            for _ in 0..240 { stereo.extend([0.2_f32, -0.3]); }
            deliver_audio(&mut session.lock().unwrap(), 2, 1, &stereo);
            let frame = match rx.try_recv().unwrap() {
                AudioPipelineEvent::Frame(frame) => frame,
                _ => panic!("expected one audio frame"),
            };
            assert_eq!(frame.frame_samples_per_channel, 240);
            assert!(rx.try_recv().is_err(), "one 5 ms packet, not two");
            let expected_peak = if channels == 1 { 0.05 } else { 0.3 };
            assert!((frame.input_peak_linear - expected_peak).abs() < 0.01, "peak {}", frame.input_peak_linear);
            producer.stop();
        }
    }

    #[tokio::test]
    async fn a_full_audio_queue_still_delivers_the_terminal_error() {
        let session = Shared::default();
        session.lock().unwrap().capture = Some((0, 0));
        let (tx, mut rx) = mpsc::channel(4);
        let encoder = OpusAudioEncoder::new(OpusEncoderConfig::default()).unwrap();
        let producer = open_audio(&session, AudioCaptureConfig::default(), tx, encoder).unwrap();
        let generation = session.lock().unwrap().audio.as_ref().unwrap().generation;
        session.lock().unwrap().note_audio_ready(generation);
        let pcm = vec![0.2_f32; 480];
        for _ in 0..3 { deliver_audio(&mut session.lock().unwrap(), 2, 1, &pcm); }
        // Queue now holds Started + 3 frames. The failure must not be dropped.
        session.lock().unwrap().note_audio_failed(generation);
        assert!(session.lock().unwrap().audio.is_none());
        drop(producer);
        for _ in 0..4 { assert!(rx.try_recv().is_ok()); }
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            match rx.try_recv() {
                Ok(AudioPipelineEvent::Error { .. }) => break,
                _ if std::time::Instant::now() < deadline => tokio::time::sleep(std::time::Duration::from_millis(10)).await,
                _ => panic!("terminal error was dropped under backpressure"),
            }
        }
        // Reopening the same stream ID is unaffected by the delayed error.
        let (tx2, mut rx2) = mpsc::channel(4);
        let encoder2 = OpusAudioEncoder::new(OpusEncoderConfig::default()).unwrap();
        let _producer2 = open_audio(&session, AudioCaptureConfig::default(), tx2, encoder2).unwrap();
        let gen2 = session.lock().unwrap().audio.as_ref().unwrap().generation;
        session.lock().unwrap().note_audio_ready(gen2);
        assert!(matches!(rx2.try_recv(), Ok(AudioPipelineEvent::Started { .. })));
    }

    #[test]
    fn video_producer_set_fps_reports_only_after_native_confirmation() {
        let probe = crate::video_stream::ControlProbe::new();
        let mut live = Live {
            session: Shared::default(), sink: probe.sink(), stream_id: 1,
            fps: std::sync::atomic::AtomicU32::new(60), desktop_id: 42,
            announced: AtomicBool::new(false), lost: AtomicBool::new(false),
        };
        let ctx: *mut c_void = std::ptr::from_mut(&mut live).cast();
        live.session.lock().unwrap().capture = Some((0, ctx as usize));
        let producer = VideoProducer {
            session: Shared::default(),
            handle: Mutex::new(None),
            ctx: Mutex::new(Some(ctx as usize)),
        };
        producer.set_fps(Some(15));
        // A request alone publishes nothing; only native confirmation does.
        assert_eq!(live.fps.load(Ordering::Acquire), 60);
        let confirm = |text: &str| unsafe {
            on_event(ctx, 7, std::ffi::CString::new(text).unwrap().as_ptr(), 0);
        };
        confirm("15");
        assert_eq!(live.fps.load(Ordering::Acquire), 15);
        producer.set_fps(Some(480));
        assert_eq!(live.fps.load(Ordering::Acquire), 15, "clamped request still unconfirmed");
        confirm("60");
        assert_eq!(live.fps.load(Ordering::Acquire), 60);
        // A failed update never confirms, so the reported rate stays put.
        producer.set_fps(Some(30));
        assert_eq!(live.fps.load(Ordering::Acquire), 60);
        std::mem::forget(producer);
    }

    #[test]
    fn a_native_fps_confirmation_through_on_event_publishes_no_error() {
        let mut probe = crate::video_stream::ControlProbe::new();
        let mut live = Live {
            session: Shared::default(), sink: probe.sink(), stream_id: 1,
            fps: std::sync::atomic::AtomicU32::new(60), desktop_id: 42,
            announced: AtomicBool::new(false), lost: AtomicBool::new(false),
        };
        let ctx: *mut c_void = std::ptr::from_mut(&mut live).cast();
        live.session.lock().unwrap().capture = Some((0, ctx as usize));
        unsafe { on_event(ctx, 7, std::ffi::CString::new("15").unwrap().as_ptr(), 0) };
        assert_eq!(live.fps.load(Ordering::Acquire), 15);
        assert!(probe.drain_status().is_empty(), "confirmation must not publish an error");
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
        assert_eq!(unsafe { ffi::dp_test_fps_configuration() }, 0);
        assert_eq!(unsafe { ffi::dp_test_fps_order() }, 0);
        assert_eq!(unsafe { ffi::dp_test_audio_ready_order() }, 0);
        assert_eq!(unsafe { ffi::dp_test_audio_ready_generations() }, 0, "dp_test_audio_ready_generations failed");
    }

    #[test]
    fn native_audio_startup_is_bounded_under_superseding_updates_and_isolates_replacements() {
        assert_eq!(
            unsafe { ffi::dp_test_audio_superseding_bounded() },
            0,
            "dp_test_audio_superseding_bounded failed"
        );
        assert_eq!(
            unsafe { ffi::dp_test_audio_timeout_and_replacement() },
            0,
            "dp_test_audio_timeout_and_replacement failed"
        );
    }

    #[tokio::test]
    async fn active_audio_stream_timeout_clears_macos_registration_for_replacement() {
        use deskpane_iroh::{iroh::endpoint::presets, media_transport_config, Endpoint, RelayMode, ALPN_V2};
        use deskpane_protocol::{AudioStreamState, StartAudioStream};
        use std::time::Duration;

        struct SessionProvider(Shared);
        impl AudioStreamProvider for SessionProvider {
            fn start_stream(
                &self,
                config: AudioCaptureConfig,
                event_tx: mpsc::Sender<AudioPipelineEvent>,
            ) -> Result<Box<dyn AudioStreamProducerHandle>, String> {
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
                .map_err(|e| e.to_string())?;
                open_audio(&self.0, config, event_tx, encoder)
            }
        }

        let endpoint = || {
            Endpoint::builder(presets::Minimal)
                .transport_config(media_transport_config())
                .alpns(vec![ALPN_V2.to_vec()])
                .relay_mode(RelayMode::Disabled)
                .clear_ip_transports()
                .bind_addr((std::net::Ipv4Addr::LOCALHOST, 0))
                .unwrap()
        };
        let (a, b) = (endpoint().bind().await.unwrap(), endpoint().bind().await.unwrap());
        let (conn, _peer) = tokio::join!(a.connect(b.addr(), ALPN_V2), async {
            b.accept().await.unwrap().await.unwrap()
        });
        let conn = conn.unwrap();

        let session = Shared::default();
        session.lock().unwrap().capture = Some((0, 0));
        let provider = SessionProvider(session.clone());
        let (_route, monitored) = tokio::sync::watch::channel(None);
        let (status_tx, mut status_rx) = mpsc::unbounded_channel();
        let req = StartAudioStream {
            stream_id: 11,
            ..StartAudioStream::default_low_latency()
        };

        // First registration receives no native ready/failed callback and times out.
        let first = crate::audio_stream::ActiveAudioStream::start_with_sequence_and_timeout(
            &provider,
            &req,
            conn.clone(),
            status_tx.clone(),
            None,
            monitored.clone(),
            Arc::default(),
            Duration::from_millis(50).into(),
        )
        .unwrap();
        let first_native_gen = session.lock().unwrap().audio.as_ref().unwrap().generation;
        let timed_out = tokio::time::timeout(Duration::from_millis(400), status_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(timed_out.generation, first.generation);
        assert_eq!(timed_out.state, AudioStreamState::Error);
        assert!(session.lock().unwrap().audio.is_none(), "timeout cleared old macOS registration");

        // Late native callbacks for the timed-out registration are inert.
        session.lock().unwrap().note_audio_ready(first_native_gen);
        session.lock().unwrap().note_audio_failed(first_native_gen);

        // Replacement stream reuses the same session and stream_id cleanly.
        let second = crate::audio_stream::ActiveAudioStream::start_with_sequence_and_timeout(
            &provider,
            &req,
            conn,
            status_tx,
            None,
            monitored,
            Arc::default(),
            Duration::from_millis(200).into(),
        )
        .unwrap();
        drop(first);
        let second_native_gen = session.lock().unwrap().audio.as_ref().unwrap().generation;
        assert_ne!(first_native_gen, second_native_gen);
        session.lock().unwrap().note_audio_ready(first_native_gen);
        session.lock().unwrap().note_audio_failed(first_native_gen);
        assert!(session.lock().unwrap().audio.is_some());

        session.lock().unwrap().note_audio_ready(second_native_gen);
        let running = tokio::time::timeout(Duration::from_millis(300), status_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(running.generation, second.generation);
        assert_eq!(running.state, AudioStreamState::Running);

        second.stop();
        assert!(session.lock().unwrap().audio.is_none());
        a.close().await;
        b.close().await;
    }

    #[test]
    fn a_presented_picture_binds_independent_input_and_a_loss_clears_it() {
        let probe = crate::video_stream::ControlProbe::new();
        let live = Live {
            session: Shared::default(),
            sink: probe.sink(),
            stream_id: 1,
            fps: std::sync::atomic::AtomicU32::new(60),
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
        let session = Shared::default();
        session.lock().unwrap().capture = Some((0, 0));
        let open_audio = |config, tx, encoder| open_audio(&session, config, tx, encoder);
        let audio_installed = || session.lock().unwrap().audio.is_some();
        let generation = || session.lock().unwrap().audio.as_ref().map(|hook| hook.generation).unwrap_or(0);
        let note_audio_ready = || { let gen = generation(); session.lock().unwrap().note_audio_ready(gen); };
        let note_audio_failed = || { let gen = generation(); session.lock().unwrap().note_audio_failed(gen); };
        let deliver_audio = |channels, ts, pcm: &[f32]| deliver_audio(&mut session.lock().unwrap(), channels, ts, pcm);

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
        session.lock().unwrap().audio.as_mut().unwrap().ready = false;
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
        // A late sample from the failed capture reaches no client.
        deliver_audio(2, 10, &pcm);
        assert!(rx.try_recv().is_err());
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
