pub mod opus_enc;
pub mod pipeline;
pub mod process_loopback;
#[cfg(windows)]
pub mod wasapi;

use deskpane_protocol::{
    AudioCaptureMode, AudioCodec, AUDIO_CHANNELS, AUDIO_DEFAULT_BITRATE_BPS,
    AUDIO_FRAME_DURATION_MS, AUDIO_SAMPLE_RATE_HZ, BROADCAST_STREAM_ID,
};
use thiserror::Error;

pub use opus_enc::{OpusAudioEncoder, OpusEncoderConfig};
pub use pipeline::{AudioPipelineEvent, AudioPipelineHandle};

#[derive(Debug, Error)]
pub enum AudioCaptureError {
    #[error("audio device not found: {0}")]
    DeviceNotFound(String),
    #[error("audio device invalidated or default endpoint changed: {0}")]
    DeviceInvalidated(String),
    #[error("unsupported audio capture mode: {0}")]
    UnsupportedMode(String),
    #[error("audio capture initialization failed: {0}")]
    InitFailed(String),
    #[error("audio capture read failed: {0}")]
    CaptureFailed(String),
    #[error("opus encode failed: {0}")]
    EncodeFailed(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioCaptureConfig {
    pub codec: AudioCodec,
    pub stream_id: u16,
    pub capture_mode: AudioCaptureMode,
    pub sample_rate: u32,
    pub channels: u8,
    pub frame_duration_ms: u16,
    pub bitrate_bps: u32,
}

impl Default for AudioCaptureConfig {
    fn default() -> Self {
        Self {
            stream_id: BROADCAST_STREAM_ID,
            codec: AudioCodec::Opus,
            capture_mode: AudioCaptureMode::SystemAll,
            sample_rate: AUDIO_SAMPLE_RATE_HZ,
            channels: AUDIO_CHANNELS,
            frame_duration_ms: AUDIO_FRAME_DURATION_MS,
            bitrate_bps: AUDIO_DEFAULT_BITRATE_BPS,
        }
    }
}

/// Interleaved Float32 stereo PCM chunk captured from Windows WASAPI.
#[derive(Debug, Clone)]
pub struct CapturedAudioChunk {
    pub samples_interleaved: Vec<f32>,
    pub frame_count: usize,
    pub capture_ts_us: u64,
    pub is_silent: bool,
}

/// Single PCM or Opus audio packet (e.g., 5 ms = 240 samples/ch @ 48 kHz Stereo).
#[derive(Debug, Clone)]
pub struct EncodedAudioFrame {
    pub stream_id: u16,
    pub codec: AudioCodec,
    pub capture_ts_us: u64,
    pub sample_rate: u32,
    pub channels: u8,
    pub frame_samples_per_channel: u16,
    pub payload: Vec<u8>,
    pub input_peak_linear: f32,
}

/// Unified Windows audio capture abstraction.
///
/// M2 implements `SystemAll` via `WasapiSystemLoopbackBackend`.
/// M4 plugs in `ProcessLoopback(pid)` behind this exact same trait without touching Opus encoding
/// or QUIC datagram transport.
pub trait AudioCaptureBackend: Send {
    fn format_changed(&self) -> Result<bool, AudioCaptureError>;
    fn device_name(&self) -> &str;
    fn sample_rate(&self) -> u32;
    fn channels(&self) -> u8;
    fn capture_chunk(
        &mut self,
        timeout_ms: u32,
    ) -> Result<Option<CapturedAudioChunk>, AudioCaptureError>;
    fn now_qpc_us(&self) -> u64;
}
