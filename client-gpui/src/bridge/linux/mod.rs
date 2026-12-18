//! Linux adapter: OpenH264 software decoding drawn as GPUI images.
//! Audio, keyboard capture and the clipboard are not supported yet and say so.

pub mod display;
mod video;

use std::{collections::HashMap, sync::Arc};

use async_channel::Receiver;
use deskpane_protocol::VideoCodec;
use gpui_kit::RenderImage;
use parking_lot::Mutex;

use super::*;

/// One decoded picture in BGRA, ready for GPUI's image atlas.
pub type PixelBuffer = Arc<RenderImage>;
pub struct SendablePixelBuffer(pub PixelBuffer);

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
}

impl NativeBridge {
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
                video: Mutex::default(),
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
        let label = label.filter(|l| !l.is_empty()).unwrap_or("网络视频");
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

    pub fn take_video_metrics(&self) -> (u64, u64) {
        self.video
            .lock()
            .get(&0)
            .map_or((0, 0), |v| v.take_metrics())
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
        AudioSnapshot {
            state_kind: "error".into(),
            status_description: "此平台暂不支持声音".into(),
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
    pub fn stop_network_audio(&self) {}
    pub fn set_network_audio_extra_buffer_ms(&self, _extra_ms: f64) {}
    pub fn network_audio_clock_snapshot(&self) -> AudioClockObservation {
        AudioClockObservation::default()
    }
    /// Monotonic nanoseconds on the clock used for display receipts.
    pub fn mach_now_ns() -> u64 {
        now_ns()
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
    pub fn set_cursor_hidden(&self, _hidden: bool) {}
    pub fn set_key_capture(&self, _active: bool, _system_shortcuts: bool) {}
    pub fn clipboard_change_count() -> i64 {
        0
    }
    pub fn clipboard_read_string() -> Option<String> {
        None
    }
    pub fn clipboard_write_string(_text: &str) {}
}
