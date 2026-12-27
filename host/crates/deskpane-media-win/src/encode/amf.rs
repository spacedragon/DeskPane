//! Native AMD encoder. It drives the AMF runtime of the graphics driver
//! directly instead of through Media Foundation, which hides the controls that
//! low latency streaming needs.
//!
//! The parameters follow the choices that Sunshine makes for AMF, see
//! `docs/analysis/amf-encoder-backend.md`. Everything else is DeskPane's own
//! contract: the live bitrate, one confirmed long-term reference, and a
//! quantizer floor for the single picture that shows a new scene.

use std::time::{Duration, Instant};

use deskpane_protocol::VideoCodec;

use super::{EncodeError, EncoderConfig};
use crate::ColorMatrix;

#[cfg(windows)]
mod ffi;
#[cfg(windows)]
mod session;

#[cfg(windows)]
pub(super) use session::wanted_for;
#[cfg(windows)]
pub(super) use session::AmfEncoder;

const AMD_VENDOR_ID: u32 = 0x1002;

/// Quantizer floor of a picture that cannot be predicted. At 4K it bounds the
/// picture to about 0.3 MB, where rate control alone lets through 2 to 7 MB.
const LIMITED_QP: i64 = 40;

/// After a runtime failure, keep AMF out of selection for this long.
/// The pipeline rebuilds the encoder after every error and would otherwise
/// repeat the failure forever.
const RETRY_AFTER: Duration = Duration::from_secs(600);

#[derive(Debug, Default)]
struct Failure(Option<Instant>);

impl Failure {
    fn blocks(&self, now: Instant) -> bool {
        self.0
            .is_some_and(|at| now.saturating_duration_since(at) < RETRY_AFTER)
    }
}

/// Whether to try AMF for a graphics adapter at all.
fn wanted(vendor_id: u32, failure: &Failure, now: Instant) -> bool {
    vendor_id == AMD_VENDOR_ID && !failure.blocks(now)
}

pub(super) fn cooldown_error() -> super::policy::EncoderAttemptError {
    use super::policy::{EncoderAttemptError, FailureReason, FailureStage};
    EncoderAttemptError::new(
        EncodeError::Unavailable("AMF session cooling down".into()),
        FailureStage::Cooldown,
        FailureReason::InCooldown,
        None,
        "AMF temporarily disabled after a session failure",
    )
}

/// Value of an AMF property.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Value {
    Bool(bool),
    Int64(i64),
    Size(i32, i32),
    Rate(u32, u32),
}

type Property = (&'static str, Value);

/// Names that differ between the two AMF components.
#[derive(Debug)]
struct Names {
    component: &'static str,
    target: &'static str,
    peak: &'static str,
    vbv: &'static str,
    min_qp_key: &'static str,
    min_qp_delta: &'static str,
    picture_type: &'static str,
    headers: &'static [&'static str],
    parameter_sets: &'static str,
    /// The session is useless without these.
    required: &'static [&'static str],
}

const HEVC: Names = Names {
    component: "AMFVideoEncoderHW_HEVC",
    target: "HevcTargetBitrate",
    peak: "HevcPeakBitrate",
    vbv: "HevcVBVBufferSize",
    min_qp_key: "HevcMinQP_I",
    min_qp_delta: "HevcMinQP_P",
    picture_type: "HevcForcePictureType",
    headers: &["HevcInsertHeader"],
    parameter_sets: "HevcExtraData",
    required: &[
        "HevcUsage",
        "HevcFrameSize",
        "HevcFrameRate",
        "HevcRateControlMethod",
        "HevcTargetBitrate",
        "HevcPeakBitrate",
        "HevcVBVBufferSize",
    ],
};

const H264: Names = Names {
    component: "AMFVideoEncoderVCE_AVC",
    target: "TargetBitrate",
    peak: "PeakBitrate",
    vbv: "VBVBufferSize",
    // H.264 has one floor for all picture types.
    min_qp_key: "MinQP",
    min_qp_delta: "MinQP",
    picture_type: "ForcePictureType",
    headers: &["InsertSPS", "InsertPPS"],
    parameter_sets: "ExtraData",
    required: &[
        "Usage",
        "FrameSize",
        "FrameRate",
        "RateControlMethod",
        "TargetBitrate",
        "PeakBitrate",
        "VBVBufferSize",
    ],
};

fn names(codec: VideoCodec) -> Result<&'static Names, EncodeError> {
    match codec {
        VideoCodec::Hevc => Ok(&HEVC),
        VideoCodec::H264 => Ok(&H264),
        VideoCodec::Av1 => Err(EncodeError::UnsupportedCodec(codec)),
    }
}

/// `..._PICTURE_TYPE_IDR` of both components.
const PICTURE_TYPE_IDR: i64 = 2;

/// How long one `QueryOutput` call may wait inside the driver.
const QUERY_TIMEOUT_MS: i64 = 50;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Usage {
    UltraLowLatency = 1,
    LowLatency = 2,
}

/// Properties to set before and after `Init`. The usage comes first because it
/// resets all others to its own defaults.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Plan {
    before: Vec<Property>,
    after: Vec<Property>,
}

impl Plan {
    fn new(config: &EncoderConfig, usage: Usage) -> Result<Self, EncodeError> {
        if config.chroma != deskpane_protocol::VideoChroma::Yuv420 {
            return Err(EncodeError::InvalidConfig("AMF requires NV12 input".into()));
        }
        let mut plan = match config.codec {
            VideoCodec::Hevc => Self::hevc(config, usage),
            VideoCodec::H264 => Self::h264(config, usage),
            VideoCodec::Av1 => return Err(EncodeError::UnsupportedCodec(config.codec)),
        };
        // Beyond our explicit level table let the driver negotiate the
        // profile level. A rejected format goes through normal codec fallback.
        let fps = u64::from(config.delivered_fps.max(config.fps));
        let exceeds_table = if config.codec == VideoCodec::Hevc {
            let pixels = u64::from(config.width) * u64::from(config.height);
            pixels > 8_912_896 || pixels * fps > 1_069_547_520
        } else {
            let blocks = u64::from(config.width.div_ceil(16)) * u64::from(config.height.div_ceil(16));
            blocks > 36_864 || blocks * fps > 2_073_600
        };
        if exceeds_table {
            plan.before.retain(|(name, _)| !name.ends_with("ProfileLevel"));
        }
        Ok(plan)
    }

    fn hevc(config: &EncoderConfig, usage: Usage) -> Self {
        use Value::{Bool, Int64, Rate, Size};
        let bitrate = Int64(config.bitrate_bps.into());
        let color = Color::new(config.color_matrix);
        let slots = i64::from(config.recovery);
        Self {
            before: vec![
                ("HevcUsage", Int64(usage as i64)),
                (
                    "HevcFrameSize",
                    Size(config.width as i32, config.height as i32),
                ),
                ("HevcFrameRate", Rate(config.fps.max(1), 1)),
                ("HevcProfile", Int64(1)), // Main
                ("HevcTier", Int64(1)),    // High
                ("HevcProfileLevel", Int64(hevc_level(config))),
                ("HevcQualityPreset", Int64(5)), // Balanced
                ("LowLatencyInternal", Bool(true)),
                ("HevcRateControlMethod", Int64(1)), // Latency constrained VBR
                ("HevcRateControlPreAnalysisEnable", Bool(false)),
                ("HevcEnablePreAnalysis", Bool(false)),
                ("HevcEnableVBAQ", Bool(true)),
                (
                    "HevcVBVBufferSize",
                    Int64(config.single_frame_vbv_bits().into()),
                ),
                ("HevcTargetBitrate", bitrate),
                ("HevcPeakBitrate", bitrate),
                ("HevcEnforceHRD", Bool(true)),
                ("HevcFillerDataEnable", Bool(false)),
                ("HevcGOPSPerIDR", Int64(1)),
                ("HevcGOPSize", Int64(gop(config))),
                ("HevcSlicesPerFrame", Int64(1)),
                ("HevcHeaderInsertionMode", Int64(2)), // With every IDR
                ("HevcDeBlockingFilter", Bool(false)), // True disables the filter
                ("HevcColorBitDepth", Int64(8)),
                ("HevcInputFullRangeColor", Bool(true)),
                ("HevcNominalRange", Int64(1)), // Full
                ("HevcInColorProfile", Int64(color.profile)),
                ("HevcInColorPrimaries", Int64(color.primaries)),
                ("HevcInColorTransferChar", Int64(color.transfer)),
                ("HevcInMatrixCoeff", Int64(color.matrix)),
                ("HevcOutColorProfile", Int64(color.profile)),
                ("HevcOutColorPrimaries", Int64(color.primaries)),
                ("HevcOutColorTransferChar", Int64(color.transfer)),
                ("HevcOutMatrixCoeff", Int64(color.matrix)),
                // AMF excludes intra refresh with long-term references.
                ("HevcIntraRefreshCTBsNumberPerSlot", Int64(0)),
                ("HevcMaxOfLTRFrames", Int64(slots)),
                ("HevcLTRMode", Int64(0)), // Drop references that are not requested
                ("HevcMaxNumRefFrames", Int64(1 + slots)),
                ("HevcQueryTimeout", Int64(QUERY_TIMEOUT_MS)),
            ],
            after: vec![("HevcRateControlSkipFrameEnable", Bool(false))],
        }
    }

    fn h264(config: &EncoderConfig, usage: Usage) -> Self {
        use Value::{Bool, Int64, Rate, Size};
        let bitrate = Int64(config.bitrate_bps.into());
        let color = Color::new(config.color_matrix);
        Self {
            before: vec![
                ("Usage", Int64(usage as i64)),
                ("FrameSize", Size(config.width as i32, config.height as i32)),
                ("FrameRate", Rate(config.fps.max(1), 1)),
                ("Profile", Int64(100)), // High
                ("ProfileLevel", Int64(h264_level(config))),
                ("QualityPreset", Int64(0)), // Balanced
                ("LowLatencyInternal", Bool(true)),
                ("RateControlMethod", Int64(3)), // Latency constrained VBR
                ("RateControlPreanalysisEnable", Int64(0)),
                ("EnablePreAnalysis", Bool(false)),
                ("EnableVBAQ", Bool(true)),
                (
                    "VBVBufferSize",
                    Int64(config.single_frame_vbv_bits().into()),
                ),
                ("TargetBitrate", bitrate),
                ("PeakBitrate", bitrate),
                ("MaxConsecutiveBPictures", Int64(0)),
                ("BPicturesPattern", Int64(0)),
                ("AdaptiveMiniGOP", Bool(false)),
                ("MaxOfLTRFrames", Int64(0)),
                ("MaxNumRefFrames", Int64(1)),
                ("ColorBitDepth", Int64(8)),
                ("InputFullRangeColor", Bool(true)),
                ("FullRangeColor", Bool(true)),
                ("InColorProfile", Int64(color.profile)),
                ("InColorPrimaries", Int64(color.primaries)),
                ("InColorTransferChar", Int64(color.transfer)),
                ("InMatrixCoeff", Int64(color.matrix)),
                ("OutColorProfile", Int64(color.profile)),
                ("OutColorPrimaries", Int64(color.primaries)),
                ("OutColorTransferChar", Int64(color.transfer)),
                ("OutMatrixCoeff", Int64(color.matrix)),
                ("QueryTimeout", Int64(QUERY_TIMEOUT_MS)),
            ],
            after: vec![
                ("EnforceHRD", Bool(true)),
                ("FillerDataEnable", Bool(false)),
                ("RateControlSkipFrameEnable", Bool(false)),
                ("IDRPeriod", Int64(gop(config))),
                ("IntraRefreshMBsNumberPerSlot", Int64(0)),
                ("DeBlockingFilter", Bool(true)),
                ("SlicesPerFrame", Int64(1)),
                ("CABACEnable", Int64(1)),
            ],
        }
    }
}

/// Same rule as `mft`: a client with recovery asks for keys, so spare it the
/// periodic ones.
fn gop(config: &EncoderConfig) -> i64 {
    let fps = config.delivered_fps;
    i64::from(if config.recovery {
        fps.saturating_mul(600).min(60_000)
    } else {
        fps.saturating_mul(10).max(300)
    })
}

/// Lowest level for the picture and frame rate, from the same table that
/// `EncoderConfig::max_bitrate_bps` takes the High tier ceiling from.
fn hevc_level(config: &EncoderConfig) -> i64 {
    let picture = u64::from(config.width) * u64::from(config.height);
    let rate = picture * u64::from(config.delivered_fps.max(config.fps));
    match (picture, rate) {
        (..=2_228_224, ..=66_846_720) => 120,
        (..=2_228_224, ..=133_693_440) => 123,
        (..=8_912_896, ..=267_386_880) => 150,
        (..=8_912_896, ..=534_773_760) => 153,
        _ => 156,
    }
}

fn h264_level(config: &EncoderConfig) -> i64 {
    let blocks = u64::from(config.width.div_ceil(16)) * u64::from(config.height.div_ceil(16));
    match (
        blocks,
        blocks * u64::from(config.delivered_fps.max(config.fps)),
    ) {
        (..=8_192, ..=245_760) => 40,
        (..=8_704, ..=522_240) => 42,
        (_, ..=983_040) => 51,
        _ => 52,
    }
}

/// The converter always produces full range 8 bit pictures. DeskPane has no
/// HDR path yet.
struct Color {
    profile: i64,
    primaries: i64,
    transfer: i64,
    matrix: i64,
}

impl Color {
    fn new(matrix: ColorMatrix) -> Self {
        Self {
            profile: match matrix {
                ColorMatrix::Bt601FullRange => 3,
                ColorMatrix::Bt709FullRange => 7,
            },
            primaries: matrix.vui_colour_primaries().into(),
            transfer: matrix.vui_transfer_characteristics().into(),
            matrix: matrix.vui_matrix_coefficients().into(),
        }
    }
}

/// Access to the dynamic properties of a component.
trait Properties {
    fn get(&self, name: &str) -> Option<i64>;
    fn set(&self, name: &str, value: i64) -> Result<(), String>;

    fn set_verified(&self, name: &str, value: i64) -> Result<(), String> {
        self.set(name, value)?;
        match self.get(name) {
            Some(actual) if actual == value => Ok(()),
            actual => Err(format!("{name} is {actual:?} instead of {value}")),
        }
    }
}

/// Encodes one picture with a quantizer floor and restores the previous one.
/// `encode` learns whether the floor is in effect. A driver that does not
/// restore it fails the session: never keep streaming at reduced quality.
fn with_qp_floor<T>(
    properties: &impl Properties,
    name: &str,
    encode: impl FnOnce(bool) -> Result<T, EncodeError>,
) -> Result<T, EncodeError> {
    let Some(previous) = properties.get(name).filter(|qp| *qp < LIMITED_QP) else {
        return encode(false);
    };
    if let Err(error) = properties.set_verified(name, LIMITED_QP) {
        tracing::debug!(%error, "no quantizer floor");
        // Even a failed setter can mutate the driver. Do not submit a
        // picture under an unknown floor.
        if properties.get(name) != Some(previous) {
            properties
                .set_verified(name, previous)
                .map_err(EncodeError::Backend)?;
        }
        return encode(false);
    }
    let result = encode(true);
    let restored = properties.set_verified(name, previous);
    let result = result?;
    restored.map_err(EncodeError::Backend)?;
    Ok(result)
}

/// Target and peak are equal at every committed rate. Roll back from the
/// driver's actual target: a rejected setter may still have changed it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RateState {
    Ready,
    AboveRequest,
    Retired,
}

struct LiveRate {
    vbv_bits: u32,
    state: RateState,
}

impl LiveRate {
    fn open(
        p: &impl Properties,
        names: &Names,
        config: &EncoderConfig,
    ) -> Result<Self, EncodeError> {
        let vbv_bits = p
            .get(names.vbv)
            .and_then(|v| u32::try_from(v).ok())
            .filter(|&v| v != 0)
            .ok_or_else(|| EncodeError::Unavailable(format!("cannot read {}", names.vbv)))?;
        verify_rate(p, names, config.bitrate_bps, vbv_bits).map_err(EncodeError::Unavailable)?;
        Ok(Self {
            vbv_bits,
            state: RateState::Ready,
        })
    }

    fn before_encode(&self) -> Result<(), EncodeError> {
        match self.state {
            RateState::Ready => Ok(()),
            RateState::AboveRequest => {
                Err(EncodeError::SessionLost("AMF rejected a downshift".into()))
            }
            RateState::Retired => Err(EncodeError::SessionLost("AMF rate state is unknown".into())),
        }
    }

    fn change_rate(
        &mut self,
        p: &impl Properties,
        names: &Names,
        config: &mut EncoderConfig,
        requested: u32,
    ) -> Result<(), EncodeError> {
        if self.state == RateState::Retired {
            return self.before_encode();
        }
        let mut new = config.clone();
        new.bitrate_bps = requested.clamp(1_000_000, super::MAX_BITRATE_BPS);
        // VideoEncoderHEVC.h lists VBV under static properties. Only AVC
        // permits resizing a running component's buffer (VideoEncoderVCE.h).
        let dynamic_vbv = config.codec == VideoCodec::H264;
        let vbv = if dynamic_vbv {
            new.single_frame_vbv_bits()
        } else {
            self.vbv_bits
        };
        let apply = |bps: u32, buffer: u32| {
            let current = p
                .get(names.target)
                .ok_or_else(|| format!("cannot read {}", names.target))?;
            let order = if i64::from(bps) >= current {
                [names.peak, names.target]
            } else {
                [names.target, names.peak]
            };
            for name in order {
                if p.get(name) != Some(bps.into()) {
                    p.set_verified(name, bps.into())?;
                }
            }
            if dynamic_vbv && p.get(names.vbv) != Some(buffer.into()) {
                p.set_verified(names.vbv, buffer.into())?;
            }
            // A later write may have changed an earlier property.
            verify_rate(p, names, bps, buffer)
        };
        if let Err(error) = apply(new.bitrate_bps, vbv) {
            if let Err(rollback) = apply(config.bitrate_bps, self.vbv_bits) {
                self.state = RateState::Retired;
                return Err(EncodeError::SessionLost(format!(
                    "AMF rate change failed ({error}), rollback failed ({rollback})"
                )));
            }
            // A deferred replacement can retry a different rate. Do not
            // submit another picture at a higher rate than the latest request.
            self.state = if config.bitrate_bps > new.bitrate_bps {
                RateState::AboveRequest
            } else {
                RateState::Ready
            };
            return Err(EncodeError::Backend(error));
        }
        self.state = RateState::Ready;
        self.vbv_bits = vbv;
        *config = new;
        Ok(())
    }
}

fn verify_rate(p: &impl Properties, names: &Names, bps: u32, vbv: u32) -> Result<(), String> {
    for (name, expected) in [(names.target, bps), (names.peak, bps), (names.vbv, vbv)] {
        let actual = p.get(name);
        if actual != Some(expected.into()) {
            return Err(format!("{name} is {actual:?} instead of {expected}"));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::collections::HashMap;

    use super::*;
    use Value::{Bool, Int64, Rate, Size};

    fn config(codec: VideoCodec, recovery: bool) -> EncoderConfig {
        let mut config =
            EncoderConfig::for_display(codec, 3840, 2160, 60, ColorMatrix::Bt601FullRange);
        config.bitrate_bps = 136_000_000;
        config.recovery = recovery;
        config
    }

    fn assert_planned(properties: &[Property], expected: &[Property]) {
        for expected in expected {
            let planned: Vec<_> = properties
                .iter()
                .filter(|(n, _)| *n == expected.0)
                .collect();
            assert_eq!(planned, [expected]);
        }
    }

    #[test]
    fn amf_rejects_ayuv_before_opening_a_session() {
        let mut cfg = config(VideoCodec::Hevc, false);
        cfg.chroma = deskpane_protocol::VideoChroma::Yuv444;
        assert!(matches!(
            Plan::new(&cfg, Usage::UltraLowLatency),
            Err(EncodeError::InvalidConfig(_))
        ));
    }

    #[test]
    fn hevc_follows_the_low_latency_parameters() {
        let plan = Plan::new(&config(VideoCodec::Hevc, true), Usage::UltraLowLatency).unwrap();
        assert_eq!(
            plan.before[0],
            ("HevcUsage", Int64(1)),
            "the usage resets all others"
        );
        assert_planned(
            &plan.before,
            &[
                ("HevcFrameSize", Size(3840, 2160)),
                ("HevcFrameRate", Rate(60, 1)),
                ("HevcQualityPreset", Int64(5)),
                ("LowLatencyInternal", Bool(true)),
                ("HevcRateControlMethod", Int64(1)),
                ("HevcRateControlPreAnalysisEnable", Bool(false)),
                ("HevcEnablePreAnalysis", Bool(false)),
                ("HevcEnableVBAQ", Bool(true)),
                ("HevcTargetBitrate", Int64(136_000_000)),
                ("HevcPeakBitrate", Int64(136_000_000)),
                ("HevcVBVBufferSize", Int64(136_000_000 / 60)),
                ("HevcFillerDataEnable", Bool(false)),
                ("HevcTier", Int64(1)),
                ("HevcProfileLevel", Int64(153)),
                ("HevcGOPSize", Int64(36_000)),
                ("HevcSlicesPerFrame", Int64(1)),
                ("HevcHeaderInsertionMode", Int64(2)),
                ("HevcMaxOfLTRFrames", Int64(1)),
                ("HevcMaxNumRefFrames", Int64(2)),
                ("HevcIntraRefreshCTBsNumberPerSlot", Int64(0)),
                ("HevcNominalRange", Int64(1)),
                ("HevcOutColorProfile", Int64(3)),
            ],
        );
        assert_planned(
            &plan.after,
            &[("HevcRateControlSkipFrameEnable", Bool(false))],
        );

        let plain = Plan::new(&config(VideoCodec::Hevc, false), Usage::UltraLowLatency).unwrap();
        assert_planned(
            &plain.before,
            &[
                ("HevcGOPSize", Int64(600)),
                ("HevcMaxOfLTRFrames", Int64(0)),
                ("HevcMaxNumRefFrames", Int64(1)),
            ],
        );
    }

    #[test]
    fn h264_uses_its_own_numbers_for_the_same_parameters() {
        let mut h264 = config(VideoCodec::H264, false);
        h264.color_matrix = ColorMatrix::Bt709FullRange;
        let plan = Plan::new(&h264, Usage::LowLatency).unwrap();
        assert_eq!(plan.before[0], ("Usage", Int64(2)));
        assert_planned(
            &plan.before,
            &[
                ("RateControlMethod", Int64(3)),
                ("QualityPreset", Int64(0)),
                ("ProfileLevel", Int64(52)),
                ("MaxConsecutiveBPictures", Int64(0)),
                ("BPicturesPattern", Int64(0)),
                ("RateControlPreanalysisEnable", Int64(0)),
                ("VBVBufferSize", Int64(136_000_000 / 60)),
                ("FullRangeColor", Bool(true)),
                ("OutColorProfile", Int64(7)),
            ],
        );
        assert_planned(
            &plan.after,
            &[
                ("FillerDataEnable", Bool(false)),
                ("IDRPeriod", Int64(600)),
                ("IntraRefreshMBsNumberPerSlot", Int64(0)),
                ("CABACEnable", Int64(1)),
            ],
        );
        assert!(Plan::new(&config(VideoCodec::Av1, false), Usage::UltraLowLatency).is_err());
        assert!(names(VideoCodec::Av1).is_err());
    }

    #[test]
    fn plans_set_each_property_once_and_all_required_ones() {
        for codec in [VideoCodec::Hevc, VideoCodec::H264] {
            let plan = Plan::new(&config(codec, true), Usage::UltraLowLatency).unwrap();
            for name in names(codec).unwrap().required {
                assert!(plan.before.iter().any(|(n, _)| n == name), "{name}");
            }
            let mut all: Vec<_> = plan
                .before
                .iter()
                .chain(&plan.after)
                .map(|(n, _)| *n)
                .collect();
            let count = all.len();
            all.sort_unstable();
            all.dedup();
            assert_eq!(all.len(), count);
        }
    }

    #[test]
    fn drivers_choose_levels_beyond_the_explicit_table() {
        for (codec, fps) in [(VideoCodec::Hevc, 144), (VideoCodec::H264, 90)] {
            let mut cfg = config(codec, false);
            cfg.width = 3840;
            cfg.height = 2160;
            cfg.delivered_fps = fps;
            let plan = Plan::new(&cfg, Usage::UltraLowLatency).unwrap();
            assert!(!plan.before.iter().any(|(name, _)| name.ends_with("ProfileLevel")));
        }
    }

    #[test]
    fn levels_match_the_bitrate_ceiling() {
        for (w, h, fps, hevc, h264) in [
            (1920, 1080, 30, 120, 40),
            (1920, 1080, 60, 123, 42),
            (2560, 1440, 60, 150, 51),
            (3840, 2160, 30, 150, 51),
            (3840, 2160, 60, 153, 52),
            (3840, 2160, 120, 156, 52),
        ] {
            let config = |codec| {
                let matrix = ColorMatrix::Bt601FullRange;
                let mut config = EncoderConfig::for_display(codec, w, h, fps, matrix);
                // The encoder is opened at 60 fps even when more are delivered.
                config.fps = config.fps.min(60);
                config
            };
            assert_eq!(hevc_level(&config(VideoCodec::Hevc)), hevc, "{w}x{h}@{fps}");
            assert_eq!(h264_level(&config(VideoCodec::H264)), h264, "{w}x{h}@{fps}");
        }
    }

    #[test]
    fn media_foundation_stays_for_other_vendors_failures_and_the_override() {
        let start = Instant::now();
        let ok = Failure(None);
        assert!(wanted(AMD_VENDOR_ID, &ok, start));
        use super::super::policy::EncoderPreference;
        for unset in ["", "0", "false", "off"] {
            assert_eq!(
                EncoderPreference::parse(None, Some(unset)).unwrap(),
                EncoderPreference::Auto
            );
        }
        for set in ["1", "true", "YES", " on "] {
            assert_eq!(
                EncoderPreference::parse(None, Some(set)).unwrap(),
                EncoderPreference::ForceMft
            );
        }
        for vendor in [0, 0x10de, 0x8086] {
            assert!(!wanted(vendor, &ok, start));
        }
        // A failed session does not come back with the next rebuild.
        let failed = Failure(Some(start));
        assert!(!wanted(AMD_VENDOR_ID, &failed, start));
        assert!(!wanted(AMD_VENDOR_ID, &failed, start + RETRY_AFTER / 2));
        assert!(wanted(AMD_VENDOR_ID, &failed, start + RETRY_AFTER));
    }

    /// A component that rejects selected writes or silently ignores a value.
    #[derive(Default)]
    struct Fake {
        values: RefCell<HashMap<String, i64>>,
        writes: RefCell<Vec<(String, i64)>>,
        ignored: Option<i64>,
        reject: Vec<usize>,
        fail_after_write: Option<usize>,
    }

    impl Fake {
        fn new(name: &str, value: i64) -> Self {
            let values = RefCell::new(HashMap::from([(name.to_string(), value)]));
            Self {
                values,
                ..Default::default()
            }
        }
    }

    impl Properties for Fake {
        fn get(&self, name: &str) -> Option<i64> {
            self.values.borrow().get(name).copied()
        }

        fn set(&self, name: &str, value: i64) -> Result<(), String> {
            self.writes.borrow_mut().push((name.into(), value));
            for n in [&HEVC, &H264] {
                if name == n.target {
                    assert!(
                        value <= self.get(n.peak).unwrap(),
                        "target exceeds live peak"
                    );
                } else if name == n.peak {
                    assert!(
                        value >= self.get(n.target).unwrap(),
                        "peak below live target"
                    );
                }
            }
            if self.reject.contains(&self.writes.borrow().len()) {
                return Err(format!("rejected {name}"));
            }
            if self.ignored != Some(value) {
                self.values.borrow_mut().insert(name.into(), value);
            }
            if self.fail_after_write == Some(self.writes.borrow().len()) {
                return Err(format!("failed after writing {name}"));
            }
            Ok(())
        }
    }

    #[test]
    fn floor_covers_one_picture_and_restores_the_exact_value() {
        for name in [HEVC.min_qp_delta, HEVC.min_qp_key, H264.min_qp_delta] {
            let fake = Fake::new(name, 18);
            let seen = with_qp_floor(&fake, name, |limited| {
                assert!(limited);
                Ok(fake.get(name))
            });
            assert_eq!(seen.unwrap(), Some(LIMITED_QP));
            assert_eq!(fake.get(name), Some(18));
        }
    }

    #[test]
    fn floor_is_restored_after_an_encode_error() {
        let fake = Fake::new("MinQP", 0);
        let result = with_qp_floor(&fake, "MinQP", |_| {
            Err::<(), _>(EncodeError::Backend("lost".into()))
        });
        assert!(result.is_err());
        assert_eq!(fake.get("MinQP"), Some(0));
    }

    #[test]
    fn floor_that_stays_fails_the_session() {
        let fake = Fake {
            ignored: Some(18),
            ..Fake::new("MinQP", 18)
        };
        assert!(with_qp_floor(&fake, "MinQP", |_| Ok(())).is_err());
    }

    #[test]
    fn rejected_floor_write_can_still_require_restoration() {
        let fake = Fake {
            fail_after_write: Some(1),
            ..Fake::new("MinQP", 18)
        };
        assert!(!with_qp_floor(&fake, "MinQP", |limited| {
            assert_eq!(fake.get("MinQP"), Some(18));
            Ok(limited)
        })
        .unwrap());
        assert_eq!(fake.get("MinQP"), Some(18));
        let stuck = Fake {
            reject: vec![2],
            fail_after_write: Some(1),
            ..Fake::new("MinQP", 18)
        };
        assert!(
            with_qp_floor::<()>(&stuck, "MinQP", |_| panic!("submitted with unknown floor"))
                .is_err()
        );
    }

    #[test]
    fn floor_that_is_ignored_or_unnecessary_is_not_claimed() {
        let unlimited = |fake: &Fake| {
            let limited = with_qp_floor(fake, "MinQP", Ok).unwrap();
            assert!(!limited);
        };
        unlimited(&Fake {
            ignored: Some(LIMITED_QP),
            ..Fake::new("MinQP", 18)
        });
        for fake in [Fake::default(), Fake::new("MinQP", 42)] {
            unlimited(&fake);
            assert!(fake.writes.borrow().is_empty());
        }
    }

    fn rate_fixture(codec: VideoCodec, from: u32) -> (Fake, EncoderConfig, LiveRate) {
        let n = names(codec).unwrap();
        let mut cfg = config(codec, false);
        cfg.bitrate_bps = from;
        let fake = Fake::new(n.vbv, cfg.single_frame_vbv_bits().into());
        for name in [n.peak, n.target] {
            fake.values
                .borrow_mut()
                .insert(name.to_string(), from.into());
        }
        let rate = LiveRate::open(&fake, n, &cfg).unwrap();
        (fake, cfg, rate)
    }

    const DIRECTIONS: [(u32, u32); 2] = [(20_000_000, 60_000_000), (60_000_000, 20_000_000)];

    #[test]
    fn a_partial_rate_change_restores_the_previous_properties() {
        for (from, to) in DIRECTIONS {
            for (codec, reject) in [
                (VideoCodec::Hevc, 2),
                (VideoCodec::H264, 2),
                (VideoCodec::H264, 3),
            ] {
                let n = names(codec).unwrap();
                let (mut fake, mut cfg, mut rate) = rate_fixture(codec, from);
                fake.reject.push(reject);
                let previous = fake.values.borrow().clone();
                assert!(matches!(
                    rate.change_rate(&fake, n, &mut cfg, to),
                    Err(EncodeError::Backend(_))
                ));
                assert_eq!(*fake.values.borrow(), previous);
                assert_eq!(cfg.bitrate_bps, from);
                assert_eq!(rate.vbv_bits, cfg.single_frame_vbv_bits());
                assert_eq!(rate.before_encode().is_ok(), from < to);

                // No replacement was available. Retry between the two rates on this component.
                fake.writes.borrow_mut().clear();
                fake.reject.clear();
                let middle = 40_000_000;
                rate.change_rate(&fake, n, &mut cfg, middle).unwrap();
                assert!(rate.before_encode().is_ok());
                assert_eq!(cfg.bitrate_bps, middle);
                assert_eq!(
                    fake.writes.borrow()[0].0,
                    if from < to { n.peak } else { n.target }
                );
                let vbv = if codec == VideoCodec::Hevc {
                    from / 60
                } else {
                    middle / 60
                };
                assert_eq!(rate.vbv_bits, vbv);
                verify_rate(&fake, n, middle, vbv).unwrap();
            }
        }
    }

    #[test]
    fn rollback_restores_the_actual_avc_buffer_even_if_the_failed_write_took_effect() {
        for (from, to) in DIRECTIONS {
            let (mut fake, mut cfg, mut rate) = rate_fixture(VideoCodec::H264, from);
            let previous = cfg.single_frame_vbv_bits() + 123;
            fake.values
                .borrow_mut()
                .insert(H264.vbv.into(), previous.into());
            rate.vbv_bits = previous;
            fake.fail_after_write = Some(3);
            assert!(matches!(
                rate.change_rate(&fake, &H264, &mut cfg, to),
                Err(EncodeError::Backend(_))
            ));
            verify_rate(&fake, &H264, from, previous).unwrap();
            assert_eq!(rate.vbv_bits, previous);
        }
    }

    #[test]
    fn failed_or_unverified_rollback_prevents_reuse_even_if_reopening_is_deferred() {
        for (from, to) in DIRECTIONS {
            for (codec, reject) in [(VideoCodec::Hevc, 2), (VideoCodec::H264, 3)] {
                for silent in [false, true] {
                    let n = names(codec).unwrap();
                    let (mut fake, mut cfg, mut rate) = rate_fixture(codec, from);
                    fake.reject.push(reject);
                    if silent {
                        fake.ignored = Some(from.into());
                    } else {
                        fake.reject.push(reject + 1);
                    }
                    assert!(matches!(
                        rate.change_rate(&fake, n, &mut cfg, to),
                        Err(EncodeError::SessionLost(_))
                    ));
                    assert!(rate.before_encode().is_err());
                    fake.reject.clear();
                    fake.ignored = None;
                    fake.writes.borrow_mut().clear();
                    assert!(rate.change_rate(&fake, n, &mut cfg, 40_000_000).is_err());
                    assert!(rate.before_encode().is_err());
                    assert!(fake.writes.borrow().is_empty());
                    assert_eq!(cfg.bitrate_bps, from);
                }
            }
        }
    }

    #[test]
    fn rate_changes_keep_the_peak_above_the_target_and_hevc_vbv_static() {
        for (from, to) in DIRECTIONS {
            let (mut fake, mut cfg, mut rate) = rate_fixture(VideoCodec::Hevc, from);
            fake.ignored = Some(to.into());
            assert!(rate.change_rate(&fake, &HEVC, &mut cfg, to).is_err());
            fake.ignored = None;
            rate.change_rate(&fake, &HEVC, &mut cfg, to).unwrap();
            assert!(fake
                .writes
                .borrow()
                .iter()
                .all(|(name, _)| name != HEVC.vbv));
            verify_rate(&fake, &HEVC, to, from / 60).unwrap();
        }
    }
}
