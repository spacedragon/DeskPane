use deskpane_protocol::{VideoChroma, VideoCodec};
use thiserror::Error;

use crate::ColorMatrix;
#[cfg(any(windows, test))]
mod async_wait;
#[cfg(any(windows, test))]
mod mft_output;
#[cfg(any(windows, test))]
mod vbv;
#[cfg(any(windows, test))]
mod hevc_ltr;
#[cfg(any(windows, test))]
mod ltr;
#[cfg(any(windows, test))]
mod sample_clock;
#[cfg(any(windows, test))]
mod scene_cut;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Recovery {
    #[default]
    Normal,
    Anchor,
    /// Encoder reference ID, independent of the picture's capture time.
    Mark(u64),
    /// Use the same encoder ID that was confirmed by Mark.
    Ltr(u64),
    Compact,
    Full,
}

#[cfg(any(windows, test))]
#[cfg_attr(not(windows), allow(dead_code))]
mod amf;
#[cfg(any(windows, test))]
pub mod intel;
#[cfg(windows)]
pub mod mft;
#[cfg(windows)]
pub mod nvenc;
#[cfg(any(windows, test))]
pub mod policy;

#[cfg(windows)]
use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11Texture2D};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EncoderTier {
    Nvenc,
    Amf,
    IntelQsv,
    MediaFoundationHw,
    MediaFoundationSw,
    #[cfg(target_os = "linux")]
    X264,
    #[cfg(target_os = "linux")]
    Vaapi,
    #[cfg(target_os = "linux")]
    OpenH264,
    #[cfg(target_os = "macos")]
    VideoToolbox,
}

impl EncoderTier {
    pub fn name(self) -> &'static str {
        match self {
            Self::Nvenc => "NVENC",
            Self::Amf => "AMF",
            Self::IntelQsv => "INTEL-QSV",
            Self::MediaFoundationHw => "MFT-HW",
            Self::MediaFoundationSw => "MFT-SW",
            #[cfg(target_os = "linux")]
            Self::X264 => "libx264",
            #[cfg(target_os = "linux")]
            Self::Vaapi => "VA-API",
            #[cfg(target_os = "linux")]
            Self::OpenH264 => "OpenH264",
            #[cfg(target_os = "macos")]
            Self::VideoToolbox => "VideoToolbox",
        }
    }
}

/// Keep the path ceiling at the HEVC level 5.2 High tier bitrate.
pub const MAX_BITRATE_BPS: u32 = 240_000_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncoderConfig {
    pub recovery: bool,
    pub codec: VideoCodec,
    pub width: u32,
    pub height: u32,
    /// Pre-allocated upper resolution bound for dynamic `nvEncReconfigureEncoder` (M4 resize).
    pub max_width: u32,
    pub max_height: u32,
    /// Frame rate the encoder is opened with, see `pipeline::programmed_bps`.
    pub fps: u32,
    /// Frames that will really be encoded per second.
    pub delivered_fps: u32,
    pub bitrate_bps: u32,
    pub color_matrix: ColorMatrix,
    pub chroma: VideoChroma,
}

/// A driver may only accept a nominal 60 Hz clock. Try the actual rate
/// first, then preserve the sample budget and delivered level on one retry.
#[cfg(any(windows, test))]
fn open_at_rate<T, E>(mut cfg: EncoderConfig, mut open: impl FnMut(EncoderConfig) -> Result<T, E>) -> Result<T, E> {
    if cfg.fps <= 60 {
        return open(cfg);
    }
    open(cfg.clone()).or_else(|_| {
        cfg.bitrate_bps = crate::pipeline::programmed_bps(cfg.bitrate_bps, 60, cfg.fps).max(1_000_000);
        cfg.fps = 60;
        open(cfg)
    })
}

/// Only client cap changes can reselect the format. Measured sample demand
/// never enters this decision. Coalesce rapid changes and remember failures.
#[cfg(any(windows, test))]
pub(crate) struct FormatRate {
    active: u32,
    attempted: u32,
    attempts: u8,
    retry: Option<std::time::Instant>,
}

#[cfg(any(windows, test))]
impl FormatRate {
    pub(crate) fn new(fps: u32) -> Self {
        Self { active: fps, attempted: fps, attempts: 0, retry: None }
    }

    pub(crate) fn change(&mut self, fps: u32, now: std::time::Instant) -> bool {
        if fps == self.active || self.retry.is_some_and(|at| now < at) {
            return false;
        }
        if fps != self.attempted {
            self.attempted = fps;
            self.attempts = 0;
        }
        if self.attempts >= 2 {
            return false;
        }
        self.attempts += 1;
        self.retry = Some(now + std::time::Duration::from_secs(1));
        true
    }

    pub(crate) fn confirm(&mut self, fps: u32) {
        self.active = fps;
        self.attempts = 0;
    }
}

/// Prefer HEVC when H.264 would exceed level 5.2. Keep every negotiated
/// fallback, including H.264 alone for clients without HEVC.
#[cfg(any(windows, test))]
fn codecs_for_rate(prefs: &[VideoCodec], width: u32, height: u32, fps: u32) -> Vec<VideoCodec> {
    let mut codecs = prefs.to_vec();
    let blocks = u64::from(width.div_ceil(16)) * u64::from(height.div_ceil(16));
    if blocks > 36_864 || blocks.saturating_mul(u64::from(fps)) > 2_073_600 {
        if let Some(index) = codecs.iter().position(|c| *c == VideoCodec::Hevc) {
            codecs[..=index].rotate_right(1);
        }
    }
    codecs
}

#[test]
fn high_rates_prefer_a_negotiated_format_without_removing_fallbacks() {
    use VideoCodec::{H264, Hevc};
    let codecs = |prefs: &[VideoCodec], fps| codecs_for_rate(prefs, 3840, 2160, fps);
    assert_eq!(codecs(&[H264, Hevc], 60), [H264, Hevc]);
    assert_eq!(codecs(&[H264, Hevc], 90), [Hevc, H264]);
    assert_eq!(codecs(&[H264], 120), [H264]);
    assert!(codecs(&[], 120).is_empty());
}

impl EncoderConfig {
    pub fn for_display(
        codec: VideoCodec,
        width: u32,
        height: u32,
        fps: u32,
        color_matrix: ColorMatrix,
    ) -> Self {
        Self::for_display_with_chroma(codec, width, height, fps, color_matrix, VideoChroma::Yuv420)
    }

    pub fn for_display_with_chroma(
        codec: VideoCodec,
        width: u32,
        height: u32,
        fps: u32,
        color_matrix: ColorMatrix,
        chroma: VideoChroma,
    ) -> Self {
        let clamped_fps = fps.clamp(crate::pipeline::MIN_FPS, crate::pipeline::MAX_FPS);
        // Good quality for common desktop content, and the starting point before
        // the path is known: 4K ~45 Mbps, 1440p ~24 Mbps, 1080p ~15 Mbps.
        // Clients without rate control stay here. See also `max_bitrate_bps`.
        let pixels = u64::from(width) * u64::from(height);
        let default_bitrate = if pixels >= 3840 * 2160 {
            45_000_000
        } else if pixels >= 2560 * 1440 {
            24_000_000
        } else {
            15_000_000
        };
        Self {
            codec,
            width,
            height,
            recovery: false,
            max_width: width.max(3840),
            max_height: height.max(2160),
            fps: clamped_fps,
            delivered_fps: clamped_fps,
            bitrate_bps: default_bitrate,
            color_matrix,
            chroma,
        }
    }

    /// Highest bitrate that the network controller may request.
    ///
    /// For HEVC this is the High tier limit of the lowest level that fits the
    /// picture and frame rate (H.265 tables A.8 and A.9). Every decoder for the
    /// format must handle it, and at 0.3 to 0.5 bits per pixel more bits no
    /// longer change the picture visibly. H.264 needs about half as much again
    /// for the same quality, within its own High profile level (table A-1).
    pub fn max_bitrate_bps(&self, tier: EncoderTier) -> u32 {
        // Entropy coding time grows with the bitrate. The CPU fallbacks keep
        // the rate they are known to sustain.
        #[cfg(target_os = "linux")]
        if tier == EncoderTier::X264 {
            return self.bitrate_bps;
        }
        if tier == EncoderTier::MediaFoundationSw {
            return self.bitrate_bps;
        }
        let picture = u64::from(self.width) * u64::from(self.height);
        let rate = picture * u64::from(self.fps);
        let hevc = [
            (2_228_224, 66_846_720, 30),    // 4
            (2_228_224, 133_693_440, 50),   // 4.1
            (8_912_896, 267_386_880, 100),  // 5
            (8_912_896, 534_773_760, 160),  // 5.1
        ]
        .into_iter()
        .find(|&(size, samples, _)| picture <= size && rate <= samples)
        .map_or(MAX_BITRATE_BPS, |(_, _, mbps)| mbps * 1_000_000);
        if self.codec != VideoCodec::H264 {
            return hevc;
        }
        let blocks = u64::from(self.width.div_ceil(16)) * u64::from(self.height.div_ceil(16));
        let level = match blocks * u64::from(self.fps) {
            0..=245_760 => 25_000_000,       // 4
            245_761..=522_240 => 62_500_000, // 4.2
            _ => MAX_BITRATE_BPS,
        };
        level.min(hevc / 2 * 3)
    }

    /// Tight single-frame VBV buffer size in bits (`averageBitRate / fps`) to prevent encoder queuing.
    pub fn single_frame_vbv_bits(&self) -> u32 {
        let fps = self.fps.max(1);
        (self.bitrate_bps / fps).max(64_000)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodedVideoFrame {
    pub recovery: Recovery,
    pub codec: VideoCodec,
    pub is_idr: bool,
    pub capture_ts_us: u64,
    pub width: u32,
    pub height: u32,
    /// Encoded Annex-B bitstream bytes (IDR frames always include VPS/SPS/PPS inline).
    pub annex_b: Vec<u8>,
}

#[derive(Debug, Error)]
pub enum EncodeError {
    #[error("hardware encoder unavailable: {0}")]
    Unavailable(String),
    #[error("unsupported codec {0:?}")]
    UnsupportedCodec(VideoCodec),
    #[error("invalid encoder configuration: {0}")]
    InvalidConfig(String),
    #[error("encoder session capacity reached: {0}")]
    SessionLimit(String),
    /// A failed rate update left no safe session to keep during deferred reopening.
    #[error("encoder session lost: {0}")]
    SessionLost(String),
    #[error("hardware encode error: {0}")]
    Backend(String),
}

/// Hardware low-latency video encoder abstraction (NVENC, AMF or Media Foundation MFT).
pub trait HardwareVideoEncoder: Send {
    fn tier(&self) -> EncoderTier;
    fn codec(&self) -> VideoCodec;
    fn config(&self) -> &EncoderConfig;
    #[cfg(windows)]
    fn prepare(&mut self, _plan: Recovery) -> bool {
        false
    }

    #[cfg(windows)]
    fn drain_ready(&mut self) -> Result<Vec<EncodedVideoFrame>, EncodeError> {
        Ok(Vec::new())
    }

    /// Raw verified buffer setting, or zero when unavailable on AMD.
    #[cfg(windows)]
    fn game_buffer(&mut self, _game: bool) -> Option<u32> {
        None
    }

    fn intel_hevc(&self) -> bool {
        false
    }

    /// Keep the live session and let the measured-byte gate limit throughput
    /// when a driver rejects a downshift and reopening would block capture.
    fn keep_on_rate_rejection(&self, _desired: u32) -> bool {
        false
    }

    fn rate_control(&self) -> (bool, Option<u32>) {
        (false, None)
    }

    /// Encodes a single GPU NV12 (`420f`) texture synchronously with zero frame reordering.
    #[cfg(windows)]
    fn encode_nv12(
        &mut self,
        nv12_texture: &ID3D11Texture2D,
        capture_ts_us: u64,
        force_idr: bool,
    ) -> Result<Vec<EncodedVideoFrame>, EncodeError>;

    /// Dynamically updates target bitrate without destroying the hardware session (`nvEncReconfigureEncoder`).
    fn reconfigure_bitrate(&mut self, new_bitrate_bps: u32) -> Result<(), EncodeError>;
}

/// Creates the best available hardware encoder on Windows (vendor-native -> MFT-HW -> MFT-SW),
/// honoring client codec preferences (e.g. `[Hevc, H264]`) and manual overrides.
#[cfg(windows)]
pub fn create_hardware_encoder(
    device: &ID3D11Device,
    width: u32,
    height: u32,
    fps: u32,
    codec_prefs: &[VideoCodec],
    recovery: bool,
    color_matrix: ColorMatrix,
) -> Result<Box<dyn HardwareVideoEncoder>, EncodeError> {
    create_encoder_at_rate(device, (width, height), fps, codec_prefs, recovery, color_matrix, |_| u32::MAX)
}

#[cfg(windows)]
pub(crate) fn create_encoder_at_rate(
    device: &ID3D11Device,
    dims: (u32, u32),
    fps: u32,
    codec_prefs: &[VideoCodec],
    recovery: bool,
    color_matrix: ColorMatrix,
    initial_bps: impl Fn(EncoderTier) -> u32,
) -> Result<Box<dyn HardwareVideoEncoder>, EncodeError> {
    create_encoder_with_diagnostics(device, dims, fps, codec_prefs, recovery, color_matrix, policy::PixelFormat::Nv12, None, initial_bps)
        .map(|(enc, _)| enc)
        .map_err(|(err, _)| err)
}

#[cfg(windows)]
type EncoderSelection = Result<
    (Box<dyn HardwareVideoEncoder>, policy::EncoderDiagnostics),
    (EncodeError, Box<policy::EncoderDiagnostics>),
>;

#[cfg(windows)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn create_encoder_with_diagnostics(
    device: &ID3D11Device,
    (width, height): (u32, u32),
    fps: u32,
    codec_prefs: &[VideoCodec],
    recovery: bool,
    color_matrix: ColorMatrix,
    pixel_format: policy::PixelFormat,
    last_runtime_failure: Option<policy::EncoderAttempt>,
    initial_bps: impl Fn(EncoderTier) -> u32,
) -> EncoderSelection {
    let adapter = policy::adapter_info_for(device);
    let preference = match policy::EncoderPreference::from_env() {
        Ok(pref) => pref,
        Err(_) => {
            let mut diag = policy::EncoderDiagnostics::new(
                "invalid",
                pixel_format,
            );
            let msg = format!("unrecognized {} value", policy::ENCODER_PREF_ENV);
            let codec = codec_prefs.first().copied().unwrap_or(VideoCodec::Hevc);
            let attempt = policy::EncoderAttempt::new(
                EncoderTier::MediaFoundationHw,
                codec,
                policy::FailureStage::ManualOverride,
                policy::FailureReason::InvalidConfig,
                None,
                Some(&msg),
            );
            tracing::warn!(env = policy::ENCODER_PREF_ENV, "invalid manual encoder override");
            diag.last_failure = Some(attempt.clone());
            diag.push_attempt(attempt);
            return Err((EncodeError::InvalidConfig(msg), Box::new(diag)));
        }
    };

    let config = |codec, tier| {
        let mut cfg = EncoderConfig::for_display(codec, width, height, fps, color_matrix);
        cfg.bitrate_bps = cfg.bitrate_bps.min(initial_bps(tier).max(2_000_000));
        cfg.chroma = pixel_format.chroma();
        cfg.recovery = recovery && codec == VideoCodec::Hevc && cfg.chroma == VideoChroma::Yuv420;
        cfg
    };

    let now = std::time::Instant::now();
    let result = policy::with_global_state(pixel_format, |tracker, limiter| {
        policy::select_encoder_with(
            &adapter,
            &codecs_for_rate(codec_prefs, width, height, fps),
            preference,
            pixel_format,
            last_runtime_failure,
            tracker,
            limiter,
            now,
            |backend, codec| {
                open_at_rate(config(codec, backend), |cfg| match backend {
                    EncoderTier::Nvenc => nvenc::NvencEncoder::new_with_diagnostics(device, cfg)
                        .map(|enc| policy::CandidateOpenSuccess {
                            encoder: Box::new(enc) as Box<dyn HardwareVideoEncoder>,
                            recovery_retry_used: false,
                        }),
                    EncoderTier::Amf => {
                        if !amf::wanted_for(adapter.vendor_id) {
                            return Err(amf::cooldown_error());
                        }
                        amf::AmfEncoder::new_with_diagnostics(device, cfg).map(
                            |(enc, recovery_retry_used)| policy::CandidateOpenSuccess {
                                encoder: Box::new(enc) as Box<dyn HardwareVideoEncoder>,
                                recovery_retry_used,
                            },
                        )
                    }
                    EncoderTier::IntelQsv => Err(intel::IntelQsvBackend::unavailable_error(codec)),
                    EncoderTier::MediaFoundationHw => {
                        let mut hw_cfg = cfg;
                        let mut recovery_retry_used = false;
                        let res = mft::MftHardwareEncoder::new_hardware(device, hw_cfg.clone())
                            .or_else(|err| {
                                if !hw_cfg.recovery {
                                    return Err(err);
                                }
                                hw_cfg.recovery = false;
                                recovery_retry_used = true;
                                mft::MftHardwareEncoder::new_hardware(device, hw_cfg)
                            });
                        res.map(|enc| policy::CandidateOpenSuccess {
                            encoder: Box::new(enc) as Box<dyn HardwareVideoEncoder>,
                            recovery_retry_used,
                        })
                        .map_err(|err| policy::classify_init_error(backend, codec, err))
                    }
                    EncoderTier::MediaFoundationSw => {
                        mft::MftHardwareEncoder::new_software(device, cfg)
                            .map(|enc| policy::CandidateOpenSuccess {
                                encoder: Box::new(enc) as Box<dyn HardwareVideoEncoder>,
                                recovery_retry_used: false,
                            })
                            .map_err(|err| policy::classify_init_error(backend, codec, err))
                    }
                })
            },
        )
    });

    if let Ok((ref enc, ref diag)) = result {
        tracing::info!(
            backend = enc.tier().name(),
            codec = enc.codec().label(),
            vendor = adapter.vendor.name(),
            preference = %diag.preference,
            fallback_used = diag.fallback_used,
            recovery_retry_used = diag.recovery_retry_used,
            width,
            height,
            fps,
            "initialized Windows video encoder"
        );
    }
    result
}

/// Probes whether this Host supports hardware HEVC 4:4:4 encoding and GPU AYUV conversion.
pub fn probe_hevc_444_support() -> bool {
    #[cfg(windows)]
    {
        nvenc::probe_default_adapter_hevc_444()
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// Construct a replacement before relinquishing a working session. Never
/// silently change tier, codec, dimensions or color space during a rate change.
#[cfg(windows)]
pub fn reopen_at_rate(
    device: &ID3D11Device,
    current: &dyn HardwareVideoEncoder,
    bitrate_bps: u32,
) -> Result<Box<dyn HardwareVideoEncoder>, EncodeError> {
    let mut cfg = current.config().clone();
    cfg.bitrate_bps = bitrate_bps;
    reopen_with_config(device, current.tier(), cfg)
}

/// Prepare a replacement on the same backend without retiring the live encoder.
#[cfg(windows)]
pub(crate) fn reopen_with_config(
    device: &ID3D11Device,
    tier: EncoderTier,
    cfg: EncoderConfig,
) -> Result<Box<dyn HardwareVideoEncoder>, EncodeError> {
    Ok(match tier {
        EncoderTier::Nvenc => Box::new(nvenc::NvencEncoder::new(device, cfg)?),
        EncoderTier::Amf => Box::new(amf::AmfEncoder::new(device, cfg)?),
        EncoderTier::IntelQsv => return Err(intel::IntelQsvBackend::unavailable_error(cfg.codec).error),
        EncoderTier::MediaFoundationHw => Box::new(mft::MftHardwareEncoder::new_hardware(device, cfg)?),
        EncoderTier::MediaFoundationSw => Box::new(mft::MftHardwareEncoder::new_software(device, cfg)?),
    })
}

/// Cached Annex-B parameter sets (VPS/SPS/PPS) extracted from encoder output or sequence headers.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct CachedParameterSets {
    pub vps: Option<Vec<u8>>,
    pub sps: Option<Vec<u8>>,
    pub pps: Option<Vec<u8>>,
}

impl CachedParameterSets {
    /// Updates cached VPS/SPS/PPS from any Annex-B bitstream chunk.
    pub fn update_from_annex_b(&mut self, codec: VideoCodec, data: &[u8]) {
        for nalu in split_annex_b_nalus(data) {
            let Some(&first) = nalu.first() else {
                continue;
            };
            match codec {
                VideoCodec::Hevc => match (first >> 1) & 0x3F {
                    32 => self.vps = Some(nalu.to_vec()),
                    33 => self.sps = Some(nalu.to_vec()),
                    34 => self.pps = Some(nalu.to_vec()),
                    _ => {}
                },
                VideoCodec::H264 => match first & 0x1F {
                    7 => self.sps = Some(nalu.to_vec()),
                    8 => self.pps = Some(nalu.to_vec()),
                    _ => {}
                },
                VideoCodec::Av1 => {}
            }
        }
    }

    /// Ensures an IDR Access Unit includes inline VPS/SPS/PPS parameter sets for VideoToolbox.
    pub fn ensure_idr_inline(&mut self, codec: VideoCodec, annex_b: Vec<u8>) -> Vec<u8> {
        self.update_from_annex_b(codec, &annex_b);
        let (mut has_vps, mut has_sps, mut has_pps) = (false, false, false);
        for nalu in split_annex_b_nalus(&annex_b) {
            let Some(&first) = nalu.first() else {
                continue;
            };
            match codec {
                VideoCodec::Hevc => match (first >> 1) & 0x3F {
                    32 => has_vps = true,
                    33 => has_sps = true,
                    34 => has_pps = true,
                    _ => {}
                },
                VideoCodec::H264 => match first & 0x1F {
                    7 => has_sps = true,
                    8 => has_pps = true,
                    _ => {}
                },
                VideoCodec::Av1 => {}
            }
        }

        let needs_prepend = match codec {
            VideoCodec::Hevc => !(has_vps && has_sps && has_pps),
            VideoCodec::H264 => !(has_sps && has_pps),
            VideoCodec::Av1 => false,
        };
        if !needs_prepend {
            return annex_b;
        }

        let mut prefix = Vec::new();
        if codec == VideoCodec::Hevc && !has_vps {
            if let Some(vps) = &self.vps {
                prefix.extend_from_slice(&[0, 0, 0, 1]);
                prefix.extend_from_slice(vps);
            }
        }
        if !has_sps {
            if let Some(sps) = &self.sps {
                prefix.extend_from_slice(&[0, 0, 0, 1]);
                prefix.extend_from_slice(sps);
            }
        }
        if !has_pps {
            if let Some(pps) = &self.pps {
                prefix.extend_from_slice(&[0, 0, 0, 1]);
                prefix.extend_from_slice(pps);
            }
        }
        if prefix.is_empty() {
            return annex_b;
        }
        prefix.extend_from_slice(&annex_b);
        prefix
    }
}

/// Splits an Annex-B bitstream into raw NALU slices (without start codes).
pub fn split_annex_b_nalus(data: &[u8]) -> Vec<&[u8]> {
    let mut nalus = Vec::new();
    let mut i = 0usize;
    let mut current_start: Option<usize> = None;

    while i < data.len() {
        let start_len = if i + 3 < data.len()
            && data[i] == 0
            && data[i + 1] == 0
            && data[i + 2] == 0
            && data[i + 3] == 1
        {
            4
        } else if i + 2 < data.len() && data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            3
        } else {
            0
        };

        if start_len > 0 {
            if let Some(start) = current_start {
                if start < i {
                    nalus.push(&data[start..i]);
                }
            }
            i += start_len;
            current_start = Some(i);
        } else {
            i += 1;
        }
    }

    if let Some(start) = current_start {
        if start < data.len() {
            nalus.push(&data[start..]);
        }
    }
    nalus
}

/// Inspects an Annex-B bitstream to detect whether it contains an IDR / random-access keyframe NALU.
pub fn annex_b_contains_idr(codec: VideoCodec, data: &[u8]) -> bool {
    let mut i = 0usize;
    while i + 3 < data.len() {
        let start_len = if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            3
        } else if i + 4 < data.len()
            && data[i] == 0
            && data[i + 1] == 0
            && data[i + 2] == 0
            && data[i + 3] == 1
        {
            4
        } else {
            i += 1;
            continue;
        };
        let nalu_idx = i + start_len;
        if nalu_idx < data.len() {
            let b = data[nalu_idx];
            match codec {
                VideoCodec::Hevc => {
                    let nal_type = (b >> 1) & 0x3F;
                    // IDR_W_RADL (19), IDR_N_LP (20), CRA_NUT (21)
                    if matches!(nal_type, 19..=21) {
                        return true;
                    }
                }
                VideoCodec::H264 => {
                    let nal_type = b & 0x1F;
                    // Coded slice of an IDR picture (5)
                    if nal_type == 5 {
                        return true;
                    }
                }
                VideoCodec::Av1 => {}
            }
        }
        i = nalu_idx + 1;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encoder_config_calculates_single_frame_vbv() {
        let cfg = EncoderConfig::for_display(
            VideoCodec::Hevc,
            3840,
            2160,
            60,
            ColorMatrix::Bt601FullRange,
        );
        assert_eq!(cfg.bitrate_bps, 45_000_000);
        assert_eq!(cfg.single_frame_vbv_bits(), 750_000);
    }

    #[test]
    fn bitrate_ceiling_follows_size_frame_rate_codec_and_encoder() {
        use EncoderTier::*;
        let max = |codec, w, h, fps, tier| {
            EncoderConfig::for_display(codec, w, h, fps, ColorMatrix::Bt601FullRange)
                .max_bitrate_bps(tier)
                / 100_000
        };
        for (w, h, fps, hevc, h264) in [
            (1280, 720, 60, 300, 250),
            (1920, 1080, 30, 300, 250),
            (1920, 1080, 60, 500, 625),
            (1920, 1080, 120, 1000, 1500),
            (2560, 1440, 60, 1000, 1500),
            (3840, 2160, 30, 1000, 1500),
            (3840, 2160, 60, 1600, 2400),
            (3840, 2160, 120, 2400, 2400),
        ] {
            assert_eq!(max(VideoCodec::Hevc, w, h, fps, Nvenc), hevc, "{w}x{h}@{fps}");
            assert_eq!(max(VideoCodec::Hevc, w, h, fps, Amf), hevc, "{w}x{h}@{fps}");
            assert_eq!(max(VideoCodec::H264, w, h, fps, MediaFoundationHw), h264, "{w}x{h}@{fps}");
        }
        assert_eq!(max(VideoCodec::Hevc, 3840, 2160, 60, MediaFoundationSw), 450);
    }

    #[test]
    fn annex_b_idr_detection_works_for_hevc_and_h264() {
        // HEVC VPS (32) + IDR_W_RADL (19 -> byte0 = 19 << 1 = 0x26)
        let hevc_idr = [0, 0, 0, 1, 0x40, 0x01, 0, 0, 1, 0x26, 0x01, 0xAA];
        assert!(annex_b_contains_idr(VideoCodec::Hevc, &hevc_idr));
        // HEVC TRAIL_R (1 -> byte0 = 0x02)
        let hevc_p = [0, 0, 0, 1, 0x02, 0x01, 0xBB];
        assert!(!annex_b_contains_idr(VideoCodec::Hevc, &hevc_p));

        // H.264 SPS (7) + IDR (5 -> 0x65)
        let h264_idr = [0, 0, 0, 1, 0x67, 0x42, 0, 0, 1, 0x65, 0x88];
        assert!(annex_b_contains_idr(VideoCodec::H264, &h264_idr));
        // H.264 non-IDR (1 -> 0x41)
        let h264_p = [0, 0, 0, 1, 0x41, 0x9A];
        assert!(!annex_b_contains_idr(VideoCodec::H264, &h264_p));
    }

    #[test]
    fn cached_parameter_sets_prepends_missing_headers_on_idr() {
        let mut cache = CachedParameterSets::default();
        // First H.264 IDR contains SPS (7) + PPS (8) + IDR (5).
        let first_idr = vec![
            0, 0, 0, 1, 0x67, 0x64, 0x00, 0x33, 0, 0, 0, 1, 0x68, 0xEE, 0, 0, 0, 1, 0x65, 0x88,
        ];
        let out1 = cache.ensure_idr_inline(VideoCodec::H264, first_idr.clone());
        assert_eq!(out1, first_idr);

        // Subsequent IDR omits SPS/PPS -> cache prepends them inline.
        let bare_idr = vec![0, 0, 0, 1, 0x65, 0x99, 0xAA];
        let out2 = cache.ensure_idr_inline(VideoCodec::H264, bare_idr);
        let nalus = split_annex_b_nalus(&out2);
        assert_eq!(nalus.len(), 3);
        assert_eq!(nalus[0][0] & 0x1F, 7);
        assert_eq!(nalus[1][0] & 0x1F, 8);
        assert_eq!(nalus[2][0] & 0x1F, 5);

        // HEVC VPS/SPS/PPS caching and prepend
        let mut hevc_cache = CachedParameterSets::default();
        let hevc_hdr = vec![
            0, 0, 0, 1, 0x40, 0x01, 0x11, // VPS (32)
            0, 0, 0, 1, 0x42, 0x01, 0x22, // SPS (33)
            0, 0, 0, 1, 0x44, 0x01, 0x33, // PPS (34)
        ];
        hevc_cache.update_from_annex_b(VideoCodec::Hevc, &hevc_hdr);
        let hevc_bare_idr = vec![0, 0, 0, 1, 0x26, 0x01, 0xAA];
        let hevc_out = hevc_cache.ensure_idr_inline(VideoCodec::Hevc, hevc_bare_idr);
        let hevc_nalus = split_annex_b_nalus(&hevc_out);
        assert_eq!(hevc_nalus.len(), 4);
        assert_eq!((hevc_nalus[0][0] >> 1) & 0x3F, 32);
        assert_eq!((hevc_nalus[1][0] >> 1) & 0x3F, 33);
        assert_eq!((hevc_nalus[2][0] >> 1) & 0x3F, 34);
        assert_eq!((hevc_nalus[3][0] >> 1) & 0x3F, 19);
    }

    #[test]
    fn encoder_tier_names_distinguish_hw_and_sw_mft() {
        assert_eq!(EncoderTier::Nvenc.name(), "NVENC");
        assert_eq!(EncoderTier::Amf.name(), "AMF");
        assert_eq!(EncoderTier::IntelQsv.name(), "INTEL-QSV");
        assert_eq!(EncoderTier::MediaFoundationHw.name(), "MFT-HW");
        assert_eq!(EncoderTier::MediaFoundationSw.name(), "MFT-SW");
    }

    #[test]
    fn hevc_sps_chroma_format_idc_distinguishes_420_and_444() {
        // Minimal valid HEVC SPS RBSP builder helper for 4:2:0 (1) and 4:4:4 (3).
        fn make_sps(chroma_idc: u8) -> Vec<u8> {
            let mut bits = Vec::<bool>::new();
            let push = |bits: &mut Vec<bool>, val: u64, n: usize| {
                for i in (0..n).rev() {
                    bits.push(((val >> i) & 1) != 0);
                }
            };
            let push_ue = |bits: &mut Vec<bool>, val: u32| {
                let code = u64::from(val) + 1;
                let lz = 63 - code.leading_zeros() as usize;
                for _ in 0..lz {
                    bits.push(false);
                }
                push(bits, code, lz + 1);
            };
            push(&mut bits, 0, 4); // vps_id
            push(&mut bits, 0, 3); // max_sub_layers_minus1
            push(&mut bits, 1, 1); // temporal_id_nesting_flag
            bits.extend(std::iter::repeat_n(false, 96)); // general profile_tier_level (12 bytes)
            push_ue(&mut bits, 0); // sps_id
            push_ue(&mut bits, u32::from(chroma_idc));
            bits.push(true); // rbsp trailing bit
            let mut nalu = vec![33 << 1, 1];
            let mut zeros = 0u8;
            for chunk in bits.chunks(8) {
                let mut byte = 0u8;
                for (i, &b) in chunk.iter().enumerate() {
                    if b {
                        byte |= 1 << (7 - i);
                    }
                }
                if zeros >= 2 && byte <= 3 {
                    nalu.push(3);
                    zeros = 0;
                }
                nalu.push(byte);
                zeros = if byte == 0 { zeros + 1 } else { 0 };
            }
            nalu
        }

        assert_eq!(hevc_sps_chroma_format_idc(&make_sps(1)), Some(1));
        assert_eq!(hevc_sps_chroma_format_idc(&make_sps(3)), Some(3));
        assert_eq!(hevc_sps_chroma_format_idc(&[]), None);
        assert_eq!(hevc_sps_chroma_format_idc(&[0x40, 0x01, 0x00, 0x00]), None);
    }
}

/// Parses `chroma_format_idc` (`0..=3`) from a raw HEVC SPS NALU (ISO/IEC 23008-2 §7.3.2.2.1).
/// Returns `3` for YUV 4:4:4, `1` for YUV 4:2:0, or `None` if malformed/truncated.
pub fn hevc_sps_chroma_format_idc(sps_nalu: &[u8]) -> Option<u8> {
    if sps_nalu.len() < 4 || ((sps_nalu[0] >> 1) & 0x3F) != 33 {
        return None;
    }
    let mut rbsp = Vec::with_capacity(sps_nalu.len() - 2);
    let mut zeros = 0u8;
    for &b in &sps_nalu[2..] {
        if zeros >= 2 && b == 3 {
            zeros = 0;
            continue;
        }
        rbsp.push(b);
        zeros = if b == 0 { zeros + 1 } else { 0 };
    }
    struct Reader<'a> {
        bytes: &'a [u8],
        bit: usize,
    }
    impl Reader<'_> {
        fn read_bit(&mut self) -> Option<bool> {
            let idx = self.bit >> 3;
            let b = *self.bytes.get(idx)?;
            let shift = 7 - (self.bit & 7);
            self.bit += 1;
            Some(((b >> shift) & 1) != 0)
        }
        fn read_bits(&mut self, n: usize) -> Option<u32> {
            let mut v = 0u32;
            for _ in 0..n {
                v = (v << 1) | u32::from(self.read_bit()?);
            }
            Some(v)
        }
        fn skip(&mut self, n: usize) -> Option<()> {
            if self.bit + n > self.bytes.len() * 8 {
                return None;
            }
            self.bit += n;
            Some(())
        }
        fn read_ue(&mut self) -> Option<u32> {
            let mut zeros = 0usize;
            while !self.read_bit()? {
                zeros += 1;
                if zeros > 31 {
                    return None;
                }
            }
            if zeros == 0 {
                return Some(0);
            }
            let suffix = self.read_bits(zeros)?;
            Some(((1u32 << zeros) - 1) + suffix)
        }
    }
    let mut r = Reader {
        bytes: &rbsp,
        bit: 0,
    };
    r.skip(4)?; // sps_video_parameter_set_id
    let max_sub_layers_minus1 = r.read_bits(3)? as usize;
    r.skip(1)?; // sps_temporal_id_nesting_flag
    r.skip(96)?; // general profile_tier_level
    let mut sub_profile = Vec::with_capacity(max_sub_layers_minus1);
    let mut sub_level = Vec::with_capacity(max_sub_layers_minus1);
    for _ in 0..max_sub_layers_minus1 {
        sub_profile.push(r.read_bit()?);
        sub_level.push(r.read_bit()?);
    }
    if max_sub_layers_minus1 > 0 {
        r.skip((8 - max_sub_layers_minus1) * 2)?;
    }
    for i in 0..max_sub_layers_minus1 {
        if sub_profile[i] {
            r.skip(88)?;
        }
        if sub_level[i] {
            r.skip(8)?;
        }
    }
    r.read_ue()?; // sps_seq_parameter_set_id
    let chroma_idc = r.read_ue()?;
    (chroma_idc <= 3).then_some(chroma_idc as u8)
}

#[cfg(any(windows, test))]
fn set_codec_property(support_hr: i32, write: impl FnOnce() -> i32) -> Result<(), String> {
    // windows-rs Result<()> maps S_FALSE to success. Only S_OK means supported.
    if support_hr != 0 {
        return Err(format!("unsupported (HRESULT {support_hr:#x})"));
    }
    let hr = write();
    if hr != 0 {
        return Err(format!("SetValue HRESULT {hr:#x}"));
    }
    Ok(())
}

#[cfg(test)]
#[test]
fn codec_support_and_set_failures_are_not_success() {
    for hr in [1, -1] {
        assert!(set_codec_property(hr, || panic!("unsupported property written")).is_err());
        assert!(set_codec_property(0, || hr).is_err());
    }
    assert!(set_codec_property(0, || 0).is_ok());
}

#[test]
fn both_picture_size_and_live_rate_change_the_negotiated_format() {
    use VideoCodec::{H264, Hevc};
    let prefs = [H264, Hevc];
    assert_eq!(codecs_for_rate(&prefs, 5120, 2880, 30), [Hevc, H264]);
    assert_eq!(codecs_for_rate(&[H264], 5120, 2880, 30), [H264]);
    let cfg = EncoderConfig::for_display(Hevc, 3840, 2160, 90, ColorMatrix::Bt601FullRange);
    assert_eq!(cfg.delivered_fps, 90);
    assert_eq!(codecs_for_rate(&prefs, cfg.width, cfg.height, cfg.delivered_fps), [Hevc, H264]);
}

#[test]
fn live_format_refresh_is_bounded_and_cold_open_can_fall_back() {
    use std::time::{Instant, Duration};
    let t = Instant::now();
    let mut rate = FormatRate::new(30);
    assert!(!rate.change(30, t));
    assert!(rate.change(75, t));
    rate.confirm(75);
    assert!(!rate.change(75, t + Duration::from_secs(1)));
    assert!(rate.change(90, t + Duration::from_secs(1)));
    assert!(!rate.change(120, t + Duration::from_millis(1110)));
    assert!(rate.change(120, t + Duration::from_secs(2)));
    let mut attempts = Vec::new();
    let config = EncoderConfig::for_display(VideoCodec::Hevc, 3840, 2160, 120, ColorMatrix::Bt601FullRange);
    let result = open_at_rate(config, |cfg| {
        attempts.push((cfg.fps, cfg.delivered_fps, cfg.bitrate_bps));
        if cfg.fps > 60 { Err(()) } else { Ok(()) }
    });
    assert!(result.is_ok());
    assert_eq!(attempts, [(120,120,45_000_000), (60,120,22_500_000)]);
}

#[test]
fn failed_live_formats_are_retried_but_never_become_active_by_attempt() {
    let t = std::time::Instant::now();
    let mut rate = FormatRate::new(30);
    assert!(rate.change(75,t));
    assert!(!rate.change(30,t));
    assert!(rate.change(75,t+std::time::Duration::from_secs(2)));
    assert!(!rate.change(75,t+std::time::Duration::from_secs(5)));
    assert_eq!(rate.active,30);
    assert!(rate.change(90,t+std::time::Duration::from_secs(6)));
    rate.confirm(90);
    assert_eq!(rate.active,90);
    assert!(!rate.change(90,t+std::time::Duration::from_secs(9)));
}
