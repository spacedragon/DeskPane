//! Synthetic video for runs that must not capture the real screen.

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use deskpane_host::{
    session::HostRuntime,
    video_stream::{VideoSink, VideoStreamProducerHandle, VideoStreamProvider},
};
use deskpane_media_win::{
    EncodedVideoFrame, EncoderTier, StreamPipelineConfig, StreamPipelineEvent,
};
use deskpane_protocol::VideoCodec;

pub fn install(runtime: &mut HostRuntime) {
    runtime.audio_stream_provider = None;
    runtime.video_stream_provider = Some(Arc::new(TestPicture));
}

/// Only the identity, nothing of the desktop's content.
fn desktop_id() -> u64 {
    #[cfg(windows)]
    return deskpane_media_win::capture::dxgi::current_desktop_id().unwrap_or(0);
    #[cfg(not(windows))]
    1
}

struct TestPicture;

struct Stop(Arc<AtomicBool>);
impl VideoStreamProducerHandle for Stop {
    fn request_idr(&self) {}
    fn stop(&self) {
        self.0.store(true, Ordering::Release);
    }
}

/// Encoded once with the platform's own encoder: Media Foundation on Windows,
/// OpenH264 on Linux, VideoToolbox on macOS.
fn picture(codec: VideoCodec, width: u32, height: u32) -> Result<Vec<u8>, String> {
    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    return crate::bridge::NativeBridge::encode_synthetic_annex_b_for_test(codec, width, height)
        .map_err(|code| format!("encoder error {code:#x}"));
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    Err(format!("no encoder for {codec:?} {width}x{height}"))
}

impl VideoStreamProvider for TestPicture {
    fn start_stream(
        &self,
        config: StreamPipelineConfig,
        sink: VideoSink,
    ) -> Result<Box<dyn VideoStreamProducerHandle>, String> {
        let (width, height) = (1920, 1080);
        let offered = config.codec_prefs.iter().copied();
        let (codec, data) = offered
            .filter_map(|codec| Some((codec, picture(codec, width, height).ok()?)))
            .next()
            .ok_or("no codec in common")?;
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        std::thread::spawn(move || {
            let mut open = sink.push(StreamPipelineEvent::Started {
                cursor_mode: config.cursor_mode,
                stream_id: config.stream_id,
                codec,
                tier: EncoderTier::MediaFoundationSw,
                width,
                height,
                fps: 30,
            });
            let mut time = 0;
            while open && !stopped.load(Ordering::Acquire) {
                open = sink.push(StreamPipelineEvent::Frame(EncodedVideoFrame {
                    recovery: Default::default(),
                    codec,
                    is_idr: true,
                    capture_ts_us: time,
                    width,
                    height,
                    annex_b: data.clone(),
                }));
                // Input is only accepted for the desktop the picture shows.
                open = open
                    && sink.push(StreamPipelineEvent::Capture {
                        acquire: deskpane_media_win::pipeline::AcquireSample {
                            ordinary: Some(true),
                            ..Default::default()
                        },
                        polled_at: Instant::now(),
                        desktop_id: desktop_id(),
                        idle: false,
                        reused: false,
                        wait_us: 0,
                        convert_us: 0,
                        encode_us: 0,
                        target_bps: 0,
                        rate: (false, None),
                    });
                time += 33_333;
                std::thread::sleep(Duration::from_millis(33));
            }
        });
        Ok(Box::new(Stop(stop)))
    }
}
