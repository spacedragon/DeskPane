pub mod audio;
pub mod capture;
pub mod color;
pub mod encode;
pub mod pipeline;

pub use audio::{
    AudioCaptureBackend, AudioCaptureConfig, AudioCaptureError, AudioPipelineEvent,
    AudioPipelineHandle, CapturedAudioChunk, EncodedAudioFrame, OpusAudioEncoder,
    OpusEncoderConfig,
};
pub use capture::{
    CaptureBackend, CaptureError, CapturedGpuFrame, CursorBitmapFormat, CursorBitmapPayload,
    CursorPosition, CursorShapeDelta, CursorShapeProvider, RectI32,
};
pub use color::{ColorMatrix, YuvMatrixCoefficients};
pub use encode::{
    EncodeError, EncodedVideoFrame, EncoderConfig, EncoderTier, HardwareVideoEncoder,
};
pub use pipeline::{StreamPipelineConfig, StreamPipelineEvent, StreamPipelineHandle};

#[cfg(windows)]
pub use audio::pipeline::spawn_audio_stream_pipeline;
#[cfg(windows)]
pub use audio::wasapi::WasapiSystemLoopbackBackend;
#[cfg(windows)]
pub use capture::dxgi::{DxgiCaptureBackend, DxgiCursorProvider};
#[cfg(windows)]
pub use color::d3d11_nv12::{D3d11Nv12Converter, Plan1CursorOverlay};
#[cfg(windows)]
pub use encode::mft::MftHardwareEncoder;
#[cfg(windows)]
pub use encode::nvenc::NvencEncoder;
#[cfg(windows)]
pub use pipeline::spawn_display_stream_pipeline;
